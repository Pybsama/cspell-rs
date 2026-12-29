//! The commands that look at words and dictionaries: `trace`, `suggestions`, `dictionaries` and `check`.
use crate::paths::{self, PathText};
use crate::check::{Checker, Named, apply_language};
use crate::cli::{Check, Common, Dictionaries, Suggest, Trace, either};
use crate::dict::{Hit, adjust_words};
use crate::session::{Input, Linter, Session, Setup};
use crate::settings::{Settings, Source};
use crate::suggest::Options;
use crate::term::{self, Cell, Paint, columns, pad, table, width};
use crate::uni::{case_locale, len16};
use crate::validate::{is_numeric, next_possible_word};
use crate::{glob, split};
use anyhow::{Result, bail};
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::{BufRead, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

const WIDTH: usize = 120;

fn current_dir() -> Result<String> {
    paths::cwd().map_err(Into::into)
}

/// Configuration for the current folder. Mistakes in it end the command.
fn open(common: &Common, extra: Settings) -> Result<Session> {
    crate::node::allow(common.allow_js);
    let cwd = current_dir()?;
    let extra = Settings { load_default_configuration: common.default_configuration(), ..extra };
    let session = Session::new(&glob::dir(".", &cwd), &cwd, Setup { extra, ..Setup::new(&common.config) });
    let mut err = term::stderr();
    for e in session.global_errors.iter().chain(&session.main.errors) {
        writeln!(err, "Configuration {e}")?;
    }
    err.flush()?;
    if !session.main.errors.is_empty() {
        bail!("Configuration errors.");
    }
    Ok(session)
}

/// Settings for a text of a language.
fn settings(session: &Session, locale: &Option<String>, language_id: Option<&str>) -> Settings {
    let mut s = session.settings();
    if locale.is_some() {
        s.language = locale.clone();
    }
    let ids = language_id.map(|id| vec![id.to_owned()]).or_else(|| s.language_id.clone()).unwrap_or_else(|| vec!["plaintext".into()]);
    apply_language(&mut s, &ids);
    s
}

/// Order of names as people expect it.
fn collator(language: Option<&str>) -> icu_collator::CollatorBorrowed<'static> {
    let first = language.unwrap_or("en").split(',').next().unwrap_or("en").trim();
    let locale = icu_locale_core::Locale::try_from_str(first).unwrap_or(icu_locale_core::locale!("en"));
    icu_collator::Collator::try_new(locale.into(), Default::default()).expect("collation data")
}

/// Words of the command line, then lines of standard input.
fn each_word(words: &[String], stdin: bool, prompt: bool, f: &mut dyn FnMut(&str) -> Result<()>) -> Result<()> {
    words.iter().try_for_each(|w| f(w))?;
    if !stdin {
        return Ok(());
    }
    let ask = || {
        if prompt {
            print!("> ");
            let _ = std::io::stdout().flush();
        }
    };
    ask();
    for line in std::io::stdin().lock().lines() {
        f(&line?)?;
        ask();
    }
    Ok(())
}

/// `formatDictionaryLocation`
fn location(place: &str, width: usize, format: &str, cwd: &str) -> String {
    let near = if Path::new(place).is_absolute() { glob::relative(cwd, place) } else { place.to_owned() };
    let module = near.rfind("node_modules");
    let show = |text: &str| if Path::new(place).is_absolute() { paths::native(text) } else { text.to_owned() };
    match format {
        "hide" => String::new(),
        "short" => {
            let start = if module.is_some() { "[node_modules]/" } else if near.starts_with("../..") { "…/" } else if near.starts_with("../") { "../" } else { "" };
            format!("{start}{}", place.rsplit('/').next().unwrap_or(place))
        }
        "full" => show(place),
        _ => {
            let near = module.map_or(&*near, |i| &near[i..]);
            show(&cut_path(if near.len() < place.len() { near } else { place }, width))
        }
    }
}

/// `trimMidPath`
fn cut_path(path: &str, width: usize) -> String {
    if len16(path) <= width {
        return path.to_owned();
    }
    let parts: Vec<&str> = path.split('/').collect();
    let middle = || {
        let chars: Vec<char> = path.trim().chars().collect();
        let half = width.saturating_sub(1);
        if chars.len() <= width { path.trim().to_owned() } else { chars[..half / 2].iter().chain(&['…']).chain(&chars[chars.len() - half.div_ceil(2)..]).collect() }
    };
    if len16(parts[parts.len() - 1]) > width {
        return middle();
    }
    let join = |left: usize, right: usize| Some([&parts[..left], &["…"], &parts[right..]].concat().join("/")).filter(|p| len16(p) <= width);
    let (mut left, mut right, mut last) = (0, parts.len(), None);
    for i in 0..parts.len() {
        let (l, r) = if i % 2 == 1 { (left + 1, right) } else { (left, right - 1) };
        let Some(next) = join(l, r) else { break };
        (left, right, last) = (l, r, Some(next));
    }
    last = (left + 1..right).map_while(|i| join(i, right)).last().or(last);
    last = (left + 1..right).rev().map_while(|i| join(left, i)).last().or(last);
    last.unwrap_or_else(middle)
}

/// Where the words of a dictionary come from.
fn place(d: &Named) -> String {
    let Some(def) = &d.def else {
        return format!("From Settings `{}`", d.name.trim_matches(['[', ']']));
    };
    match &def.source {
        Source::File(path) => path.text().into_owned(),
        _ if d.bundled != 0 || def.bundled_suggestions => "[bundled]".into(),
        _ => def.file.text().into_owned(),
    }
}

/// Name of a dictionary with its marks: `!` for turned off, `*` for turned on.
fn name_mark(active: bool, blocked: bool, paint: Paint) -> String {
    paint.wrap(91, 39, if blocked { "!" } else { "" }) + if active { "*" } else { " " }
}

fn name_color(active: bool, paint: Paint, text: &str) -> String {
    if active { paint.wrap(93, 39, text) } else { paint.codes("\x1b[38;5;179m", "\x1b[39m", text) }
}

struct Row {
    word: String,
    name: String,
    hit: Option<Hit>,
    fixes: Vec<String>,
    place: String,
    active: bool,
    blocked: bool,
    error: Option<String>,
}

/// Rows of one dictionary. Words of the settings are shown with the files that have them.
fn rows(checker: &Checker, d: &Named, word: &str, ignore_case: bool, compounds: bool) -> Vec<Row> {
    let row = |hit, fixes, place| Row { word: word.to_owned(), name: d.name.clone(), hit, fixes, place, active: false, blocked: false, error: d.error.clone() };
    let hit = d.find(word, ignore_case, compounds);
    let mut out = vec![];
    if hit.is_some() {
        for (kind, group) in d.groups.iter().filter(|g| !g.1.file.as_os_str().is_empty()) {
            let own = Named { dicts: checker.setting_words(*kind, &vec![group.clone()]).into_iter().collect(), ..Default::default() };
            let (hit, fixes) = (own.find(word, true, compounds), own.fixes(word));
            if hit.is_some() || !fixes.is_empty() {
                out.push(row(hit, fixes, group.file.text().into_owned()));
            }
        }
    }
    if out.is_empty() {
        out.push(row(hit, d.fixes(word), place(d)));
    }
    out
}

fn trace_row<'a>(r: &'a Row, format: &'a str, cwd: &'a str, paint: Paint) -> Vec<Cell<'a>> {
    let text = r.hit.as_ref().and_then(|h| h.found.as_ref()).unwrap_or(&r.word).replace('+', &paint.yellow("+"));
    let (forbidden, quiet) = r.hit.as_ref().map_or((false, false), |h| (h.forbidden, h.no_suggest));
    let mut word = if forbidden { paint.red(&text) } else { paint.green(&text) };
    if !r.fixes.is_empty() {
        word += &format!("->({})", r.fixes.iter().map(|f| paint.wrap(93, 39, f)).collect::<Vec<_>>().join(", "));
    }
    let found = if r.error.is_some() {
        paint.red("X")
    } else if quiet {
        paint.wrap(93, 39, "I")
    } else if forbidden {
        paint.red("!")
    } else if r.hit.is_some() {
        paint.wrap(97, 39, "*")
    } else {
        paint.wrap(2, 22, "-")
    };
    let name: String = r.name.chars().take(19).collect();
    let name = name_color(r.active, paint, &(name + &name_mark(r.active, r.blocked, paint)));
    let failed = r.error.is_some();
    let place = move |w: Option<usize>| {
        let text = location(&r.place, w.unwrap_or(WIDTH), format, cwd);
        if failed { paint.red(&text) } else { paint.white(&text) }
    };
    let mut cells = vec![Cell::Text(word), Cell::Text(found), Cell::Text(name)];
    if format != "hide" {
        cells.push(Cell::Fit(Box::new(place)));
    }
    cells
}

pub fn trace(cli: Trace) -> Result<ExitCode> {
    let off = cli.no_dictionary.iter().map(|d| format!("!{d}"));
    let extra = Settings { dictionaries: cli.dictionary.iter().cloned().chain(off).collect(), ..Default::default() };
    let session = open(&cli.common, extra)?;
    let paint = cli.common.paint();
    let mut s = settings(&session, &cli.locale, cli.language_id.as_deref());
    s.allow_compound_words = either(cli.allow_compound_words, cli.no_allow_compound_words).or(s.allow_compound_words);
    let (ignore_case, compounds) = (!cli.no_ignore_case, s.allow_compound_words == Some(true));
    let checker = Checker::default();
    let active: Vec<String> = checker.dictionaries(&s).into_iter().map(|d| d.name).collect();
    let (_, blocked) = crate::check::references(&s.dictionaries);
    s.dictionaries.retain(|d| !d.starts_with('!'));
    s.dictionaries.extend(blocked.iter().cloned().chain(s.dictionary_definitions.iter().map(|d| d.name.clone())));
    let mut all = checker.dictionaries(&s);
    let order = collator(None);
    all.sort_by(|a, b| order.compare(&a.name, &b.name));
    let mut every = checker.collection(&s, &mut vec![]);
    every.ignore_case = ignore_case;

    let mut out = term::stdout();
    let (mut matches, mut failed, mut first) = (0, false, true);
    let header = ["Word", "F", "Dictionary", "Dictionary Location"];
    let header = &header[..if cli.dictionary_path == "hide" { 3 } else { 4 }];
    let done = each_word(&cli.words, cli.stdin, false, &mut |word| {
        // cspell looks at the first word only.
        let words = std::iter::successors(next_possible_word(word, 0), |w| next_possible_word(word, w.1)).filter(|w| !is_numeric(&word[w.0..w.1]));
        let mut splits: Vec<(String, bool)> = words.flat_map(|(a, b)| split::split(word, a, b, &mut |_, w| every.has(w))).map(|p| (p.text, p.found)).collect();
        if splits.iter().all(|s| s.0 != word) {
            splits.insert(0, (word.to_owned(), every.has(word)));
        }
        for (part, found) in &splits {
            let mut list: Vec<Row> = all.par_iter().flat_map_iter(|d| rows(&checker, d, part, ignore_case, compounds)).collect();
            matches += list.iter().filter(|r| r.hit.is_some()).count();
            for r in &mut list {
                r.active = active.contains(&r.name);
                r.blocked = blocked.contains(&r.name);
            }
            list.retain(|r| cli.all || r.hit.is_some() || !r.fixes.is_empty() || !cli.only_found && r.active);
            if splits.len() > 1 {
                writeln!(out, "{}{part}: {}", if first { "" } else { "\n" }, if *found { "Found" } else { "Not Found" })?;
            }
            first = false;
            let cells: Vec<Vec<Cell>> = list.iter().map(|r| trace_row(r, &cli.dictionary_path, &session.root, paint)).collect();
            for line in table(header, &cells, columns().unwrap_or(WIDTH), &[], " ", paint) {
                writeln!(out, "{line}")?;
            }
            out.flush()?;
            let errors: Vec<(&str, &str)> = list.iter().filter_map(|r| Some((&*r.name, r.error.as_deref()?))).collect();
            if !errors.is_empty() {
                let mut err = term::stderr();
                writeln!(err, "Errors:")?;
                for (name, e) in errors {
                    writeln!(err, "{}\n\t{}", paint.wrap(1, 22, name), paint.red(e.strip_prefix("Error: ").unwrap_or(e)))?;
                }
                writeln!(err, "Dictionary Errors.")?;
                err.flush()?;
                failed = true;
                bail!("");
            }
        }
        Ok(())
    });
    if failed {
        return Ok(ExitCode::FAILURE);
    }
    done?;
    if matches == 0 {
        eprintln!("No matches found");
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}

/// A word that could replace another one, with the dictionaries that have it.
struct Close {
    word: String,
    adjusted: Option<String>,
    cost: f64,
    preferred: bool,
    names: Vec<String>,
    forbidden: bool,
    quiet: bool,
}

/// Keeps the best `count` words, and the ones that are as good as the last.
fn limit(list: &mut Vec<Close>, count: usize, ties: bool) {
    let end = (count..list.len()).find(|i| !ties || *i == 0 || list[*i].cost > list[*i - 1].cost);
    list.truncate(end.unwrap_or(list.len()));
}

struct Suggester<'a> {
    cli: &'a Suggest,
    language: Option<String>,
    dictionaries: Vec<Named>,
    /// Every dictionary with a definition.
    all: Vec<Named>,
}

impl Suggester<'_> {
    fn find(&self, word: &str) -> Vec<Close> {
        let (cli, ignore_case) = (self.cli, self.cli.no_strict);
        let options = Options { count: cli.num_suggestions, changes: cli.num_changes, timeout: Duration::from_secs(1), ties: !cli.no_include_ties };
        let lists: Vec<_> = self.dictionaries.par_iter().map(|d| d.close_words(word, &options, ignore_case)).collect();
        let mut found: Vec<_> = lists.into_iter().zip(&self.dictionaries).flat_map(|(l, d)| l.into_iter().map(|f| (f, &d.name))).collect();
        let order = collator(self.language.as_deref());
        found.sort_by(|(a, _), (b, _)| a.cost.total_cmp(&b.cost).then_with(|| order.compare(&a.word, &b.word)));
        let mut list: Vec<Close> = vec![];
        let mut known: FxHashMap<String, usize> = FxHashMap::default();
        for (f, name) in found {
            let i = *known.entry(f.word.clone()).or_insert(list.len());
            if i == list.len() {
                list.push(Close { word: f.word, adjusted: None, cost: f.cost, preferred: f.preferred, names: vec![], forbidden: false, quiet: false });
            }
            list[i].names.push(name.clone());
        }
        limit(&mut list, cli.num_suggestions, !cli.no_include_ties);
        let locale = self.language.as_deref().and_then(case_locale);
        let shown = adjust_words(word, list.iter().map(|c| (c.word.clone(), c.preferred)).collect(), locale.as_ref(), ignore_case);
        for (c, s) in list.iter_mut().zip(shown) {
            c.adjusted = s.adjusted;
            c.names.sort();
            let hit = self.all.iter().filter_map(|d| d.find(&c.word, true, false)).reduce(Hit::join);
            (c.forbidden, c.quiet) = hit.map_or((false, false), |h| (h.forbidden, h.no_suggest));
        }
        list
    }
}

/// Text from right to left, reversed for terminals that do not do it.
fn reversed(text: &str) -> Option<String> {
    let rtl = |c: char| c == ' ' || matches!(c, '\u{591}'..='\u{7ff}' | '\u{fb1d}'..='\u{fdfd}' | '\u{fe70}'..='\u{fefc}');
    let mut out = String::new();
    let mut run: Vec<char> = vec![];
    for c in text.chars() {
        if rtl(c) {
            run.push(c);
        } else {
            out.extend(run.drain(..).rev());
            out.push(c);
        }
    }
    out.extend(run.drain(..).rev());
    (out != text).then_some(out)
}

fn suggestion_word(c: &Close, text: &str, paint: Paint) -> String {
    if c.forbidden || c.quiet {
        return paint.gray(&paint.wrap(9, 29, text));
    }
    if c.adjusted.as_deref() != Some(text) {
        return text.to_owned();
    }
    let mut plain = c.word.chars();
    text.chars().map(|a| if plain.next() == Some(a) { a.to_string() } else { paint.yellow(&a.to_string()) }).collect()
}

fn show_suggestions(out: &mut impl Write, word: &str, list: &[Close], verbose: u8, elapsed: Duration, paint: Paint) -> Result<()> {
    let time = if verbose > 1 { format!(" {:.2} ms", elapsed.as_secs_f64() * 1000.0) } else { String::new() };
    let other = reversed(word).map_or(String::new(), |r| format!(" ({})", paint.yellow(&r)));
    writeln!(out, "{}{other}:{time}", paint.yellow(if word.is_empty() { "<empty>" } else { word }))?;
    if list.is_empty() {
        writeln!(out, "{}", paint.yellow(" <no suggestions>"))?;
        return Ok(());
    }
    let texts: Vec<String> = list
        .iter()
        .map(|c| {
            let w = c.adjusted.as_ref().unwrap_or(&c.word);
            reversed(w).map_or(w.clone(), |r| format!("{w} ({r})"))
        })
        .collect();
    let longest = texts.iter().map(|t| width(t)).max().unwrap_or(0);
    for (c, text) in list.iter().zip(&texts) {
        if verbose == 0 {
            let mut line = if c.forbidden || c.quiet { suggestion_word(c, text, paint) } else { text.clone() };
            if c.forbidden {
                line += &paint.red(" X");
            }
            if c.quiet {
                line += &paint.yellow(" Not suggested.");
            }
            writeln!(out, " - {}", if c.preferred { paint.yellow(&(line + " *")) } else { line })?;
            continue;
        }
        let mark = match (c.forbidden, c.preferred) {
            (true, true) => paint.red("*"),
            (true, false) => paint.red("X"),
            (false, true) => paint.yellow("*"),
            _ => " ".into(),
        };
        let quiet = if c.quiet { paint.yellow("N") } else { " ".into() };
        let names = c.names.iter().map(|n| paint.gray(n)).collect::<Vec<_>>().join(", ");
        writeln!(out, " - {} {mark}{quiet} - {} {names}", pad(&suggestion_word(c, text, paint), longest), paint.yellow(&format!("{:>4}", c.cost.to_string())))?;
    }
    Ok(())
}

pub fn suggestions(cli: Suggest) -> Result<ExitCode> {
    if cli.words.is_empty() && !cli.stdin && !cli.repl {
        <Suggest as clap::CommandFactory>::command().print_help()?;
        return Ok(ExitCode::FAILURE);
    }
    let session = open(&cli.common, Settings::default())?;
    let paint = cli.common.paint();
    let mut s = settings(&session, &cli.locale, cli.language_id.as_deref());
    let only: Vec<String> = cli.dictionaries.iter().chain(&cli.dictionary).map(|d| d.strip_prefix('=').unwrap_or(d).to_owned()).collect();
    if let Some(name) = only.iter().find(|n| !s.dictionary_definitions.iter().any(|d| d.name == **n)) {
        bail!("Unknown dictionary: \"{name}\"");
    }
    if !only.is_empty() {
        s.dictionaries = only;
    }
    let checker = Checker::default();
    let mut dictionaries = checker.dictionaries(&s);
    // The order of cspell: the largest first.
    dictionaries.sort_by_cached_key(|d| std::cmp::Reverse(d.size()));
    s.dictionaries = s.dictionary_definitions.iter().map(|d| d.name.clone()).collect();
    let all = checker.dictionaries(&s);
    let language = s.language.clone();
    let suggester = Suggester { cli: &cli, language, dictionaries, all };
    let mut out = term::stdout();
    each_word(&cli.words, cli.stdin || cli.repl, cli.repl, &mut |word| {
        let start = Instant::now();
        let list = suggester.find(word);
        show_suggestions(&mut out, word, &list, cli.verbose, start.elapsed(), paint)?;
        Ok(out.flush()?)
    })?;
    Ok(ExitCode::SUCCESS)
}

/// Texts that are too long lose one letter more than needed, as in cspell.
fn cut(text: &str, max: Option<usize>, by: fn(&str, usize) -> String) -> String {
    match max {
        Some(max) if width(text) > max => by(text, max.saturating_sub(1).max(1)),
        _ => text.to_owned(),
    }
}

/// Items of `a, b` lists.
fn items(text: &Option<String>) -> impl Iterator<Item = String> + '_ {
    text.iter().flat_map(|t| t.split(',')).map(str::trim).filter(|t| !t.is_empty()).map(str::to_owned)
}

pub fn dictionaries(cli: Dictionaries) -> Result<ExitCode> {
    let session = open(&cli.common, Settings::default())?;
    let paint = cli.common.paint();
    let file_type = cli.file_type.as_deref().map(|t| if t == "text" { "plaintext" } else { t });
    let s = settings(&session, &cli.locale, file_type);
    let (enabled, blocked) = crate::check::references(&s.dictionaries);
    let show = either(cli.enabled, cli.no_enabled);
    // Name, on, off, place and lists, languages, file types.
    let mut list: Vec<(String, bool, bool, Result<String, String>, BTreeSet<String>, BTreeSet<String>)> = vec![];
    if show != Some(false) {
        for (name, words) in [("[words]", &s.words), ("[flagWords]", &s.flag_words), ("[ignoreWords]", &s.ignore_words), ("[suggestWords]", &s.suggest_words)] {
            if !words.is_empty() {
                list.push((name.into(), true, false, Err(String::new()), BTreeSet::new(), BTreeSet::new()));
            }
        }
    }
    for d in s.dictionary_definitions.iter().filter(|d| show.is_none_or(|on| on == enabled.contains(&d.name))) {
        let place = match &d.source {
            Source::Bundled => Ok("[bundled]".into()),
            Source::File(path) => Ok(path.text().into_owned()),
            Source::Empty => Err(if d.bundled_suggestions { "[suggestWords]".into() } else { String::new() }),
            Source::Inline { words, flag, ignore, suggest } => {
                let kinds = [("[words]", words, false), ("[flagWords]", flag, false), ("[ignoreWords]", ignore, false), ("[suggestWords]", suggest, d.bundled_suggestions)];
                Err(kinds.iter().filter(|(_, l, more)| *more || l.as_ref().is_some_and(|l| !l.is_empty())).map(|k| k.0).collect::<Vec<_>>().join(", "))
            }
        };
        let uses: Vec<_> = s.language_settings.iter().filter(|l| l.settings.dictionaries.contains(&d.name)).collect();
        let locales = uses.iter().flat_map(|l| items(&l.locale)).collect();
        let types = uses.iter().flat_map(|l| items(&l.language_id)).collect();
        list.push((d.name.clone(), enabled.contains(&d.name), blocked.contains(&d.name), place, locales, types));
    }
    let order = collator(None);
    list.sort_by(|a, b| order.compare(&a.0, &b.0));
    let show_place = cli.path_format != "hide" && !cli.no_show_location;
    let columns_on = [true, cli.show_locales, cli.show_file_types, show_place];
    let pick = |on: usize| columns_on[on];
    let header: Vec<&str> = ["Dictionary", "Locales", "File Types", "Dictionary Location"].into_iter().enumerate().filter(|c| pick(c.0)).map(|c| c.1).collect();
    let limits: Vec<Option<usize>> = [None, Some(12), Some(40), None].into_iter().enumerate().filter(|c| pick(c.0)).map(|c| c.1).collect();
    let rows: Vec<Vec<Cell>> = list
        .iter()
        .map(|(name, on, off, place, locales, types)| {
            let mark = name_mark(*on, *off, paint);
            let name = move |w: Option<usize>| name_color(*on, paint, &(cut(name, w.map(|w| w.saturating_sub(width(&mark))), term::cut_end) + &mark));
            let text = |set: &BTreeSet<String>| {
                let text = set.iter().cloned().collect::<Vec<_>>().join(",");
                Cell::Fit(Box::new(move |w| paint.white(&cut(&text, w, term::cut_end))))
            };
            let place = match place {
                Err(lists) => Cell::Text(paint.white(lists)),
                Ok(path) => Cell::Fit(Box::new(|w| paint.white(&cut(&location(path, w.unwrap_or(WIDTH), &cli.path_format, &session.root), Some(w.unwrap_or(WIDTH)), term::cut_start)))),
            };
            [Cell::Fit(Box::new(name)), text(locales), text(types), place].into_iter().enumerate().filter(|c| pick(c.0)).map(|c| c.1).collect()
        })
        .collect();
    let mut out = term::stdout();
    for line in table(&header, &rows, columns().unwrap_or(WIDTH), &limits, " ", paint) {
        writeln!(out, "{line}")?;
    }
    out.flush()?;
    Ok(ExitCode::SUCCESS)
}

/// Part of a text: start, end, whether it was checked, and whether it is an unknown word.
type Part = (usize, usize, bool, bool);

/// `genResult` of `checkText.ts`; places count bytes.
fn parts(len: usize, checked: &[(usize, usize)], problems: &[(usize, usize)]) -> Vec<Part> {
    let mut spans: Vec<(usize, usize, bool)> = vec![];
    let mut last = 0;
    for &(start, end) in checked {
        if last < start {
            spans.push((last, start, false));
        } else if let Some(prev) = spans.last_mut().filter(|p| p.2 && p.1 == start) {
            prev.1 = end;
            last = end;
            continue;
        }
        spans.push((start, end, true));
        last = end;
    }
    spans.push((last, len, false));
    let mut out = vec![];
    let mut next = problems.iter().peekable();
    for (mut start, end, inside) in spans {
        while let Some(&(from, to)) = next.next_if(|p| p.0 < end) {
            // Unknown directives can start before the text they are in.
            let from = from.max(start);
            out.extend([(start, from, inside, false), (from, to.max(from), inside, true)]);
            start = to.max(from);
        }
        out.push((start, end, inside, false));
    }
    out.retain(|p| p.0 < p.1);
    out
}

pub fn check(cli: Check) -> Result<ExitCode> {
    let mut session = open(&cli.common, Settings::default())?;
    let paint = cli.common.paint();
    let linter = Linter {
        root: session.root.clone(),
        force: true,
        keep_text: true,
        must_find_files: true,
        validate_directives: either(cli.validate_directives, cli.no_validate_directives),
        ..Default::default()
    };
    let mut out = term::stdout();
    let (mut issues, mut report): (usize, Vec<Value>) = (0, vec![]);
    for name in &cli.files {
        let path = glob::normalize(&Path::new(&session.cwd).join(name));
        if !cli.json {
            writeln!(out, "{}\n", paint.wrap(93, 39, &format!("Check file: {name}")))?;
        }
        let mut result = if path.is_file() {
            let config = session.folder(path.parent());
            let r = linter.check(&path, &session.configs[config], Input::Disk);
            match (r.errors.first(), r.text, r.prepared) {
                (Some(e), ..) => Err(e.clone()),
                (_, Some(text), Some(prepared)) => Ok((text, prepared, r.problems)),
                _ => Err(r.reason.unwrap_or_else(|| "Binary file.".into())),
            }
        } else {
            Err("File not found".into())
        };
        if let Err(message) = &mut result {
            if cli.json {
                report.push(json!({ "filename": name, "error": message }));
                writeln!(out, "{}", serde_json::to_string_pretty(&report)?)?;
            }
            out.flush()?;
            if !cli.json {
                let mut err = term::stderr();
                writeln!(err, "{message} \"{name}\"")?;
                err.flush()?;
            }
            return Ok(ExitCode::FAILURE);
        }
        let Ok((text, prepared, problems)) = result else { continue };
        let ends = |start: usize, len: usize| {
            let mut units = 0;
            start + text[start..].chars().take_while(|c| { units += c.len_utf16(); units <= len }).map(char::len_utf8).sum::<usize>()
        };
        let problems: Vec<(usize, usize)> = problems.iter().map(|p| (p.start, ends(p.start, p.len))).collect();
        let found = parts(text.len(), &prepared.checked(&text), &problems);
        issues += found.iter().filter(|p| p.3).count();
        if !cli.json {
            for (a, b, inside, error) in found {
                let color = if !inside { 90 } else if error { 31 } else { 97 };
                write!(out, "{}", paint.wrap(color, 39, &text[a..b]))?;
            }
            writeln!(out, "\n")?;
            continue;
        }
        let mut at = 0;
        let mut list = vec![];
        for (a, b, inside, error) in found {
            let len = len16(&text[a..b]);
            let mut item = json!({ "text": &text[a..b], "startPos": at, "endPos": at + len, "flagIE": if inside { "I" } else { "E" } });
            if error {
                item["isError"] = true.into();
            }
            list.push(item);
            at += len;
        }
        report.push(json!({ "filename": name, "items": list }));
    }
    if cli.json {
        writeln!(out, "{}", serde_json::to_string_pretty(&report)?)?;
    }
    out.flush()?;
    Ok(if issues > 0 && !cli.no_exit_code { ExitCode::FAILURE } else { ExitCode::SUCCESS })
}
