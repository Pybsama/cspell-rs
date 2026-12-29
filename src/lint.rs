//! Checks files and prints what is wrong with them.
use crate::paths::{self, PathText};
use crate::cache::{self, Cache, Entry};
use crate::check::{Checker, FileConfig};
use crate::cli::{Lint, either};
use crate::dict::Suggestion;
use crate::node::Scripts;
use crate::session::{FileResult, Input, Linter, Session, Setup, parse_size};
use crate::settings::{LanguageSetting, Reporter, Settings};
use crate::template::{self, Place, Template};
use crate::term::{self, Out, Paint, wrap_words};
use crate::{config, files, glob, report, uni};
use anyhow::{Result, bail};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::{Value, json};
use std::io::{IsTerminal, Stderr, Stdout, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

const LINE: &str = "-------------------------------------------";

struct Run {
    cli: Lint,
    linter: Linter,
    /// Number of suggestions to show for each word.
    suggestions: usize,
    cache: Option<Cache>,
    /// Leave out files behind links.
    skip_links: bool,
}

/// What a run does with one file.
struct Done {
    result: FileResult,
    ms: f64,
    entry: Option<Entry>,
}

impl Run {
    /// `key` is the state of the configuration in the cache; `stdin` is set for the text of standard input.
    fn file(&self, path: &Path, config: &FileConfig, key: u64, stdin: Option<Vec<u8>>) -> Done {
        let start = Instant::now();
        let ms = || start.elapsed().as_secs_f64() * 1000.0;
        if self.skip_links && stdin.is_none() && files::through_link(&self.linter.root, path) {
            const REASON: &str = "referenced by a symbolic link, use --follow-symlinks to check it";
            let forced = self.cli.force_check;
            let result = FileResult {
                reason: (forced || self.cli.verbose > 0).then(|| REASON.to_owned()),
                errors: if forced { vec![format!("Linter: File {REASON}: \"{}\"", path.show())] } else { vec![] },
                ..Default::default()
            };
            return Done { result, ms: ms(), entry: None };
        }
        let cache = self.cache.as_ref().filter(|_| stdin.is_none());
        let (found, bytes, stamp) = cache.map_or((None, None, None), |c| c.find(path, key, self.linter.keep_text || self.linter.context.is_some(), self.linter.context));
        if let Some(result) = found {
            return Done { result, ms: ms(), entry: None };
        }
        let mut r = self.linter.check(path, config, stdin.or(bytes).map_or(Input::Disk, Input::Bytes));
        if let Some(prepared) = r.prepared.as_ref().filter(|_| self.cli.show_suggestions) {
            let mut known: FxHashMap<String, Vec<Suggestion>> = FxHashMap::default();
            for p in r.problems.iter_mut().filter(|p| !p.directive) {
                p.suggestions = known.entry(p.text.clone()).or_insert_with(|| prepared.suggest(&p.text, self.suggestions)).clone();
            }
        }
        Done { ms: ms(), entry: cache.and_then(|c| c.entry(&r, key, stamp)), result: r }
    }
}

/// Where the output of a run goes.
struct Console {
    out: Out<Stdout>,
    err: Out<Stderr>,
    paint: Paint,
    json: Vec<report::Json>,
    scripts: Option<Scripts>,
    /// Show the usual text.
    on: bool,
    /// Show errors, progress and the summary.
    loud: bool,
    errors: Vec<String>,
}

impl Console {
    fn send(&mut self, name: &str, value: Value) -> Result<()> {
        if let Some(s) = &mut self.scripts {
            self.err.flush()?;
            s.send(name, &value);
            if self.on {
                s.wait(&mut self.out)?;
                self.out.flush()?;
            } else {
                s.show(&mut self.out)?;
            }
        }
        Ok(())
    }

    /// Text of `--verbose`.
    fn info(&mut self, text: &str) -> Result<()> {
        if self.loud {
            self.err.flush()?;
            writeln!(self.out, "{}", self.paint.yellow(text))?;
            self.out.flush()?;
        }
        self.json.iter_mut().for_each(|j| j.info(text, "Info"));
        self.send("info", json!([text, "Info"]))
    }

    fn warning(&mut self, text: &str) -> Result<()> {
        if self.on {
            writeln!(self.out, "{}", self.paint.yellow(text))?;
        }
        self.json.iter_mut().for_each(|j| j.info(text, "Warning"));
        self.send("info", json!([text, "Warning"]))
    }

    fn error(&mut self, text: String) -> Result<()> {
        if self.loud {
            writeln!(self.err, "{}", self.paint.red(&text))?;
        }
        self.json.iter_mut().for_each(|j| j.error(&text));
        self.send("error", json!(report::split_error(&text)))?;
        self.errors.push(text);
        Ok(())
    }
}

/// True if an environment variable turns something on.
fn set(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| ["t", "true", "on", "yes", "1"].contains(&v.to_lowercase().trim()))
}

/// Options that reporters get, with the names of cspell.
fn reporter_options(cli: &Lint, main: &Settings) -> Value {
    let given = |list: &[String]| (!list.is_empty()).then(|| list.to_vec());
    let mut o = json!({
        "maxNumberOfProblems": main.max_number_of_problems,
        "maxDuplicateProblems": main.max_duplicate_problems,
        "minWordLength": main.min_word_length,
        "relative": !cli.no_relative,
        "mustFindFiles": !cli.no_must_find_files,
        "issues": !cli.no_issues,
        "progress": !cli.no_progress && !cli.quiet,
        "summary": !cli.no_summary && !cli.quiet,
        "exitCode": !cli.no_exit_code,
        "color": either(cli.common.color, cli.common.no_color),
        "config": given(&cli.common.config),
        "root": cli.root,
        "locale": cli.locale,
        "languageId": cli.language_id,
        "unique": cli.unique.then_some(true),
        "showContext": cli.show_context.then_some(true),
        "showSuggestions": cli.show_suggestions.then_some(true),
        "silent": cli.silent.then_some(true),
        "debug": cli.debug.then_some(true),
        "verbose": (cli.verbose > 0).then_some(true),
        "verboseLevel": (cli.verbose > 0).then_some(cli.verbose),
        "reporter": given(&cli.reporter),
        "validateDirectives": either(cli.validate_directives, cli.no_validate_directives),
    });
    o.as_object_mut().unwrap().retain(|_, v| !v.is_null());
    o
}

fn cli_settings(cli: &Lint) -> Settings {
    let marked = |mark: &str, list: &[String]| list.iter().map(|d| format!("{mark}{d}")).collect::<Vec<_>>();
    let dictionaries = [marked("!", &cli.disable_dictionary), marked("!!", &cli.dictionary), marked("!!!", &cli.no_dictionary)].concat();
    let report = cli.report.as_deref().map(|r| match r {
        "typos" => "report-common-typos",
        "flagged" => "report-flagged",
        "simple" => "report-simple",
        _ => "report-all",
    });
    Settings {
        no_config_search: either(cli.no_config_search, cli.config_search),
        load_default_configuration: cli.common.default_configuration(),
        unknown_words: report.map(str::to_owned),
        language_settings: vec![Arc::new(LanguageSetting {
            language_id: Some("*".into()),
            locale: Some("*".into()),
            settings: Settings { dictionaries, ..Default::default() },
        })],
        ..Default::default()
    }
}

/// Everything on the command line that can change the result of a file.
fn cache_options(cli: &Lint, root: &str, cwd: &str, setup: &Setup) -> String {
    let flags = (cli.show_suggestions, cli.config_search, cli.no_config_search, cli.common.default_configuration(), either(cli.validate_directives, cli.no_validate_directives), cli.force_check);
    format!(
        "{root} {cwd} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {flags:?}",
        setup.glob_root, setup.stops, cli.locale, cli.language_id, cli.report, cli.dictionary, cli.disable_dictionary, cli.no_dictionary, cli.max_file_size
    )
}

/// The cache to use, or the reason why there is none.
fn open_cache(cli: &Lint, main: &Settings, root: &str, options: &str) -> Result<Option<Cache>> {
    let setting = main.cache.clone().unwrap_or_default();
    if cli.no_cache || cli.skip_validation || !cli.cache && setting.enabled != Some(true) {
        return Ok(None);
    }
    let file = match (&cli.cache_location, &setting.location) {
        (Some(given), _) => glob::normalize(&Path::new(root).join(given)),
        (None, Some(path)) => report::inside(path, Path::new(root)).map_err(|e| anyhow::anyhow!("No cache: {e}: \"{}\". Use --cache-location to allow it.", path.show()))?,
        (None, None) => Path::new(root).join(".cspellcache"),
    };
    let metadata = cli.cache_strategy.as_ref().map_or(setting.metadata == Some(true), |s| s == "metadata");
    Ok(Some(Cache::open(file, root, metadata, cli.cache_reset, options)))
}

/// Name in progress lines, name in the list of problems and name in the report.
fn names(full: &str, root: &str, relative: bool) -> (String, String, String) {
    let Some(path) = files::stdin_path(full) else {
        let name = full.strip_prefix(root).map_or_else(|| paths::native(full), str::to_owned);
        return (name.clone(), if relative { name.clone() } else { paths::native(full) }, name);
    };
    let (a, b, c) = match path.strip_prefix(root).unwrap_or(path) {
        "/" => ("", "stdin", ""),
        "" => ("stdin", "stdin", "/"),
        name if relative => (name, name, name),
        name => return (name.to_owned(), format!("stdin://{}", paths::in_address(path)), name.to_owned()),
    };
    (a.to_owned(), b.to_owned(), c.to_owned())
}

/// Files of `--file` and `--file-list`, and how many were left out because they do not exist.
fn requested_files(cli: &Lint, root: &str, cwd: &str, follow: bool) -> Result<(Option<Vec<PathBuf>>, usize)> {
    if cli.file.is_none() && cli.file_list.is_empty() {
        return Ok((None, 0));
    }
    let mut out: Vec<PathBuf> = vec![];
    let mut missing = 0;
    let mut seen = FxHashSet::default();
    for f in cli.file.iter().flatten().flat_map(|f| f.split('\n')).map(str::trim_end).filter(|f| !f.is_empty()) {
        let named = files::named_file(f, root);
        let from_stdin = f == "stdin" || files::stdin_path(f).is_some();
        let path = named.unwrap_or_else(|| glob::normalize(&Path::new(root).join(f)));
        if !seen.insert(f) {
            continue;
        }
        if !cli.no_must_find_files || from_stdin || path.is_file() || !follow && files::through_link(root, &path) { out.push(path) } else { missing += 1 }
    }
    for list in &cli.file_list {
        let (text, base) = if list == "stdin" {
            (std::io::read_to_string(std::io::stdin())?, PathBuf::from(cwd))
        } else {
            let path = glob::normalize(&Path::new(cwd).join(list));
            if !follow && files::through_link(root, &path) {
                bail!("Error reading file list from: \"{list}\". It is referenced by a symbolic link, use --follow-symlinks to read it.");
            }
            let text = std::fs::read_to_string(&path).map_err(|_| anyhow::anyhow!("Error reading file list from: \"{list}\""))?;
            (text, path.parent().unwrap_or(Path::new("/")).to_owned())
        };
        out.extend(text.split('\n').map(str::trim_end).filter(|l| !l.is_empty()).map(|l| glob::normalize(&base.join(l))));
    }
    Ok((Some(out), missing))
}

fn issue_template(cli: &Lint, paint: Paint) -> Result<Template> {
    let text = match cli.issue_template.as_deref() {
        Some(given) if !given.is_empty() => given,
        _ if cli.words_only => template::WORDS,
        _ if cli.legacy => template::LEGACY,
        _ if cli.show_context && cli.show_suggestions => template::CONTEXT_SUGGESTIONS,
        _ if cli.show_context => template::CONTEXT,
        _ if cli.show_suggestions => template::SUGGESTIONS,
        _ if cli.no_show_suggestions => template::NO_FIX,
        _ => template::ISSUE,
    };
    Template::new(text, paint)
}

/// First lines of `-vv`.
fn header(cli: &Lint, session: &Session, globs: &[Vec<String>; 2]) -> String {
    let yes = |b: bool| if b { "Yes" } else { "No" };
    let config = match &cli.common.config[..] {
        [] => "default".to_owned(),
        [one] => one.clone(),
        _ => session.used.iter().map(|p| shown_path(p, &session.cwd)).collect::<Vec<_>>().join(", "),
    };
    let more = if globs[0].len() > 100 { ",..." } else { "" };
    format!(
        "\ncspell;\nDate: {}\nOptions:\n    verbose:   Yes\n    config:    {config}\n    exclude:   {}\n    files:     {}{more}\n    wordsOnly: {}\n    unique:    {}\n",
        term::utc_date(),
        wrap_words(&globs[1].join(", "), 60, "  ").replace('\n', "\n    "),
        globs[0].iter().take(100).map(String::as_str).collect::<Vec<_>>().join(","),
        yes(cli.words_only),
        yes(cli.unique)
    )
}

/// Path as seen from a folder, if it is inside.
fn shown_path(path: &Path, folder: &str) -> String {
    path.strip_prefix(folder).unwrap_or(path).text().into_owned()
}

/// What `-vv` says about a checked file.
fn details(r: &FileResult, ms: f64, config: &str, paint: Paint) -> Option<String> {
    let about = &r.prepared.as_ref()?.about;
    let mut names = about.dictionaries.clone();
    names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    let names = names.iter().map(|n| paint.wrap(32, 39, n)).collect::<Vec<_>>().join(", ");
    let (id, language, count) = (&about.language_id, &about.language, r.problems.len());
    Some(format!("\n  File type: {id}, Language: {language}, Issues: {count} {ms:.2}ms\n  Config file Used: {config}\n  Dictionaries Used:\n    {}", wrap_words(&names, 70, "").replace('\n', "\n    ")))
}

/// What `--debug` says about a checked file.
fn debug(r: &FileResult, paint: Paint) -> Option<String> {
    let p = r.prepared.as_ref()?;
    let quote = |t: &str| paint.wrap(32, 39, &if t.contains('\'') && !t.contains('"') { format!("\"{t}\"") } else { format!("'{}'", t.replace('\'', "\\'")) });
    let names: Vec<String> = p.about.dictionaries.iter().map(|d| quote(d)).collect();
    let short = names.len() <= 6 && names.iter().map(|n| term::width(n) + 1).sum::<usize>() < 60;
    let names = if names.is_empty() { "[]".to_owned() } else if short { format!("[ {} ]", names.join(", ")) } else { format!("[\n    {}\n  ]", names.join(",\n    ")) };
    Some(format!("Debug Config: {{\n  languageId: {},\n  enabled: {},\n  language: {},\n  dictionaries: {names}\n}}", quote(&p.about.language_id), paint.yellow(&p.enabled.to_string()), quote(&p.about.language)))
}

fn is_slow(ms: f64) -> bool {
    ms >= 1000.0
}

pub fn run(cli: Lint) -> Result<ExitCode> {
    let started = Instant::now();
    if cli.force_check {
        if cli.file.is_none() && cli.file_list.is_empty() {
            bail!("error: --force-check requires --file, --files, or --file-list to be specified");
        }
        if !cli.globs.is_empty() {
            bail!("error: mixing globs and --force-check is not supported");
        }
    }
    let max_file_size = cli.max_file_size.as_deref().map(parse_size).transpose().map_err(|e| anyhow::anyhow!("error: invalid option value for --max-file-size: {e}"))?;
    let cwd = paths::cwd()?;
    let root = glob::dir(cli.root.as_deref().unwrap_or("."), &cwd);
    if !Path::new(&root).is_dir() {
        bail!("The --root path must be an existing folder.");
    }
    if cli.globs.is_empty() && cli.file.is_none() && cli.file_list.is_empty() && cli.common.config.is_empty() && !has_files_setting(&root) {
        <Lint as clap::CommandFactory>::command().print_help()?;
        return Ok(ExitCode::FAILURE);
    }
    let paint = cli.common.paint();
    let template = issue_template(&cli, paint)?;

    // Settings of the whole run.
    let glob_root = cli.root.as_ref().map(|_| paths::bare(&root).to_owned()).or_else(|| std::env::var("CSPELL_GLOB_ROOT").ok()).filter(|r| !r.is_empty());
    crate::node::allow(cli.common.allow_js);
    let setup = Setup {
        glob_root,
        stops: cli.stop_config_search_at.iter().map(|s| (glob::normalize(&Path::new(&cwd).join(s)), false)).collect(),
        extra: cli_settings(&cli),
        ..Setup::new(&cli.common.config)
    };
    if setup.stops.iter().any(|s| !s.0.is_dir()) {
        bail!("Each --stop-config-search-at path must be an existing folder.");
    }
    let options = cache_options(&cli, &root, &cwd, &setup);
    let mut session = Session::new(&root, &cwd, setup);
    let main = session.main.clone();

    let mut reporters = main.reporters.clone().filter(|_| cli.reporter.is_empty()).unwrap_or_default();
    reporters.extend(cli.reporter.iter().map(|name| Reporter::new(name, Path::new(&cwd), Value::Null)));
    let mut scripts = vec![];
    let mut refused = vec![];
    for r in &reporters {
        match r {
            Reporter::Script(name, dir, settings) if cli.common.allow_js => scripts.push((name.clone(), dir.clone(), settings.clone())),
            Reporter::Script(name, ..) if !cli.reporter.is_empty() => bail!("Failed to load reporter {name}: it is a program of the project; use --allow-js if you trust it."),
            Reporter::Script(name, ..) => refused.push(name.clone()),
            _ => {}
        }
    }
    let json: Vec<report::Json> = reporters.iter().filter_map(|r| if let Reporter::Json(s) = r { Some(report::Json::new(s)) } else { None }).collect::<Result<_>>()?;
    let on = json.is_empty() && scripts.is_empty() || reporters.contains(&Reporter::Default);
    let mut out = term::stdout();
    let scripts = if scripts.is_empty() { None } else { Some(Scripts::new(&scripts, reporter_options(&cli, &main), paint.0, &mut out)?) };
    let mut console = Console { out, err: term::stderr(), paint, json, scripts, on, loud: on && !cli.silent, errors: vec![] };

    for name in refused {
        writeln!(console.err, "{}", paint.yellow(&format!("Reporter \"{name}\" is a program of the project and was not used; use --allow-js if you trust it.")))?;
    }

    for u in &main.unsupported {
        writeln!(console.err, "{}", paint.yellow(&format!("Setting \"{u}\" is not supported and has no effect.")))?;
    }
    for f in &cli.common.flag {
        let name = f.split_once(':').map_or(&**f, |p| p.0);
        if name != "timer" {
            writeln!(console.err, "Unknown flag: \"{name}\"")?;
        }
    }

    let from_list = cli.file.is_some() || !cli.file_list.is_empty();
    let follow = either(cli.follow_symlinks, cli.no_follow_symlinks).unwrap_or_else(|| set("CSPELL_FOLLOW_SYMLINKS"));
    let use_git = either(cli.gitignore, cli.no_gitignore).or(main.use_gitignore).unwrap_or(false);
    let git_roots = if cli.gitignore_root.is_empty() { main.gitignore_root.clone() } else { Some(cli.gitignore_root.iter().map(PathBuf::from).collect()) };
    let mut request = files::Request {
        root: root.clone(),
        cwd: cwd.clone(),
        globs: cli.globs.clone(),
        config_files: main.files.clone(),
        excludes: cli.exclude.clone(),
        ignore_paths: main.ignore_paths.clone(),
        preset_git: main.preset_git != Some(false),
        preset_worktrees: main.preset_worktrees != Some(false),
        files: None,
        dot: cli.dot.then_some(true).or(main.enable_glob_dot),
        gitignore: (use_git && !cli.force_check).then(|| files::GitIgnore::new(git_roots, &cwd)),
        force: cli.force_check,
        links: either(cli.glob_symlinks, cli.no_glob_symlinks).unwrap_or_else(|| set("CSPELL_GLOB_SYMLINKS")),
        verbose: cli.verbose,
    };
    let config_errors: Vec<String> = session.global_errors.iter().chain(&main.errors).map(|e| format!("Configuration {e}")).collect();
    let stop_early = !main.errors.is_empty() && !cli.no_exit_code && !cli.continue_on_error;
    let mut failure = None;
    let mut selection = files::Selection::default();
    if !stop_early || cli.verbose > 1 {
        let found = requested_files(&cli, &root, &cwd, follow).and_then(|(files, missing)| {
            request.files = files;
            let mut s = files::select(&request)?;
            s.skipped += missing;
            Ok(s)
        });
        match found {
            Ok(s) => selection = s,
            Err(e) => failure = Some(e),
        }
    }
    if selection.nothing_requested && cli.globs.is_empty() {
        console.err.flush()?;
        <Lint as clap::CommandFactory>::command().print_help()?;
        return Ok(ExitCode::FAILURE);
    }
    if cli.verbose > 1 {
        console.info(&header(&cli, &session, &selection.globs))?;
    }
    for g in selection.globs[0].iter().filter(|g| g.starts_with('\'') || g.ends_with('\'')) {
        console.error(format!("Linter Error: Glob starting or ending with ' (single quote) is not likely to match any files: {}.", paint.yellow(g)))?;
    }
    if cli.verbose > 1 {
        let used: Vec<String> = session.used.iter().map(|p| shown_path(p, &cwd)).collect();
        console.info(&format!("Config Files Found:\n    {}\n", if used.is_empty() { "None found".to_owned() } else { used.join("\n    ") }))?;
    }
    let mut reported: FxHashSet<String> = FxHashSet::default();
    for e in &config_errors {
        if reported.insert(e.clone()) {
            console.error(e.clone())?;
        }
    }
    let config_errors = reported.len();
    if stop_early {
        selection = Default::default();
    }
    if let Some(e) = &failure {
        console.error(format!("Linter Error: {e}"))?;
    }
    for w in &selection.warnings {
        console.warning(w)?;
    }
    for n in &selection.notes {
        console.info(n)?;
    }

    // Texts from standard input use the main configuration.
    let folder_of = |f: &'_ Path| -> Option<PathBuf> { files::stdin_path(&f.text()).is_none().then(|| f.parent().unwrap_or(Path::new("/")).to_owned()) };
    let mut by_folder: FxHashMap<Option<PathBuf>, usize> = FxHashMap::default();
    for f in &selection.files {
        let folder = folder_of(f);
        if !by_folder.contains_key(&folder) {
            by_folder.insert(folder.clone(), session.folder(folder.as_deref()));
        }
    }
    let configs = &session.configs;
    let cache = open_cache(&cli, &main, &root, &options).unwrap_or_else(|e| {
        let _ = writeln!(console.err, "{}", paint.yellow(&e.to_string()));
        None
    });
    let mut known = FxHashMap::default();
    let keys: Vec<u64> = configs.iter().map(|c| cache.as_ref().map_or(0, |k| k.key(c, &mut known))).collect();
    let mut stdin = if by_folder.contains_key(&None) {
        let mut text = vec![];
        std::io::Read::read_to_end(&mut std::io::stdin(), &mut text)?;
        Some(text)
    } else {
        None
    };

    let mut checker = Checker::default();
    checker.language_id = cli.language_id.clone().filter(|s| !s.is_empty());
    checker.locale = cli.locale.clone().filter(|s| !s.is_empty());
    let fail_fast = either(cli.fail_fast, cli.no_fail_fast).or(main.fail_fast) == Some(true);
    let linter = Linter {
        root: root.clone(),
        checker,
        preset_git: request.preset_git,
        max_file_size,
        must_find_files: !cli.no_must_find_files,
        context: if cli.show_context { Some(20) } else { template.context.then_some(usize::MAX) },
        keep_text: !console.json.is_empty() || console.scripts.is_some(),
        keep_hidden: cache.is_some() || console.scripts.is_some() || console.json.iter().any(|j| j.progress),
        hash: cache.is_some().then_some(cache::hash),
        validate_directives: either(cli.validate_directives, cli.no_validate_directives),
        force: cli.force_check,
        skip_validation: cli.skip_validation,
    };
    let mut ctx = Run { cli, linter, suggestions: main.num_suggestions.unwrap_or(5), cache, skip_links: from_list && !follow };
    let cache_in_use = ctx.cache.is_some();
    let cli = &ctx.cli;
    let progress = console.loud && !cli.no_progress && !cli.quiet;
    // On a terminal, a line about a file without problems is replaced by the next one.
    let rewind = progress && paint.0 && cli.verbose == 0 && !cli.debug && std::io::stderr().is_terminal();

    let (mut done, mut skipped, mut issues, mut errors, mut cached) = (0, 0, 0, failure.is_some() as usize, 0);
    let mut with_issues: Vec<String> = vec![];
    let mut seen: Vec<(PathBuf, bool, Option<Entry>)> = vec![];
    let mut stopped = false;
    let total = selection.files.len();
    let stream = !cli.file_list.is_empty() || cli.file.is_some() && cli.no_must_find_files;
    let digits = total.to_string().len();
    let mut unique: FxHashSet<String> = FxHashSet::default();
    let mut named: FxHashSet<String> = FxHashSet::default();
    let ready = started.elapsed();
    let mut busy = 0.0;
    'all: for chunk in selection.files.chunks(if fail_fast { 64 } else { 2048 }) {
        // The first text gets all of standard input, as in cspell.
        let work: Vec<(&PathBuf, usize, Option<Vec<u8>>)> = chunk
            .iter()
            .map(|f| {
                let folder = folder_of(f);
                (f, by_folder[&folder], folder.is_none().then(|| stdin.as_mut().map(std::mem::take).unwrap_or_default()))
            })
            .collect();
        let results: Vec<Done> = work.into_par_iter().map(|(f, i, text)| ctx.file(f, &configs[i], keys[i], text)).collect();
        for (path, Done { result: r, ms, entry }) in chunk.iter().zip(results) {
            done += 1;
            busy += ms;
            skipped += !r.processed as usize;
            cached += r.cached as usize;
            let full = path.text();
            let (name, shown, report_name) = names(&full, &root, !cli.no_relative);
            if cache_in_use && files::stdin_path(&full).is_none() {
                seen.push((path.clone(), r.cached, entry));
            }
            let count = r.problems.iter().filter(|p| p.reported).count();
            let step = report::Step { number: done, total: (!stream).then_some(total), path: &full, cwd: &cwd, ms, issues: count, errors: r.errors.len() };
            if console.scripts.is_some() {
                console.send("begin", report::begin(&step))?;
            }
            for e in &r.errors {
                errors += 1;
                console.error(e.clone())?;
            }
            let mut new_errors = 0;
            for e in &r.config_errors {
                if reported.insert(e.clone()) {
                    new_errors += 1;
                    console.error(e.clone())?;
                }
            }
            if cli.verbose > 1 {
                let config = session.files[by_folder[&folder_of(path)]].iter().map(|p| shown_path(p, &root)).next();
                let config = config.unwrap_or_else(|| session.used.iter().map(|p| shown_path(p, &root)).collect::<Vec<_>>().join(", "));
                let config = if config.is_empty() { "None found" } else { &config };
                if let Some(text) = details(&r, ms, config, paint) {
                    console.info(&text)?;
                }
            }
            if let Some(text) = cli.debug.then(|| debug(&r, paint)).flatten() {
                if console.loud {
                    console.err.flush()?;
                    writeln!(console.out, "{}", paint.cyan(&text))?;
                    console.out.flush()?;
                }
                console.json.iter_mut().for_each(|j| j.debug(&text));
                console.send("debug", text.into())?;
            }
            if !console.json.is_empty() || console.scripts.is_some() {
                let issues = report::Issues::new(&step, &r, cli.show_context.then_some(20), cli.show_suggestions);
                console.json.iter_mut().for_each(|j| j.file(&step, &r, &issues));
                if console.scripts.is_some() {
                    console.send("end", report::end(&step, &r, issues.all(true)))?;
                }
            }
            if progress {
                let state = if r.processed { String::new() } else { format!(" skipped{}", r.reason.as_ref().map(|t| format!(" ({t})")).unwrap_or_default()) };
                let bad = count > 0 || !r.errors.is_empty();
                // Lists of files are read as a stream, the total is not known yet.
                let (shown_total, digits) = if stream { (done, 0) } else { (total, digits) };
                let time = format!("{ms:.2}ms");
                let time = match ms {
                    _ if r.cached => paint.green("cached"),
                    2000.0.. => paint.wrap(91, 39, &time),
                    1000.0.. => paint.yellow(&time),
                    _ => paint.white(&time),
                };
                write!(console.err, "{done:>digits$}/{shown_total} {} {time}{state}{}", paint.gray(&name), paint.red(if bad { " X" } else { "" }))?;
                if rewind && !bad && !is_slow(ms) {
                    console.err.flush()?;
                    console.err.get_mut().rewind()?;
                } else {
                    writeln!(console.err)?;
                }
            }
            if console.loud && !cli.no_issues && count > 0 {
                console.err.flush()?;
                let uri = report::address(&full, &cwd);
                let mut width = 10.0;
                for p in r.problems.iter().filter(|p| p.reported) {
                    if !cli.unique || unique.insert(p.text.clone()) {
                        width = f64::max(width * 0.999, uni::len16(&p.text) as f64).max(10.0);
                        let place = Place { name: &shown, uri: &uri, width: width.ceil() as usize };
                        let suggestions = if p.directive || cli.show_suggestions { &p.suggestions } else { &p.fixes };
                        writeln!(console.out, "{}", template.show(p, &place, suggestions))?;
                    }
                }
                console.out.flush()?;
            }
            if count > 0 || !r.errors.is_empty() {
                if named.insert(report_name.to_owned()) {
                    with_issues.push(report_name.to_owned());
                }
                issues += count;
                if fail_fast {
                    stopped = true;
                    break 'all;
                }
            }
            errors += new_errors;
        }
        console.out.flush()?;
        console.err.flush()?;
    }
    if rewind {
        // Clears what is left of the last line.
        console.err.flush()?;
        console.err.get_mut().rewind()?;
    }
    let checked = started.elapsed();
    // After an early stop most files were not looked at.
    if let Some(Err(e)) = ctx.cache.take().filter(|_| !stopped).map(|c| c.save(seen)) {
        writeln!(console.err, "{}", paint.yellow(&format!("The cache was not saved: {e}")))?;
    }
    let cli = &ctx.cli;

    let looked_at = (done - skipped, skipped);
    let unprocessed = total + selection.skipped - done;
    done += unprocessed;
    skipped += unprocessed;
    if config_errors > 0 && !cli.no_exit_code && errors == 0 {
        errors = config_errors;
    }
    let Console { mut out, mut err, json, scripts, loud, errors: shown_errors, .. } = console;
    if loud && !cli.no_summary && !cli.quiet {
        let s = |n: usize| if n == 1 { "" } else { "s" };
        let skipped_text = if skipped > 0 { format!(", skipped: {skipped}") } else { String::new() };
        let error_text = if errors > 0 { format!(" with {errors} error{}", s(errors)) } else { String::new() };
        if !shown_errors.is_empty() {
            writeln!(err, "{LINE}")?;
        }
        let cached_text = if cached > 0 { format!(" ({cached} from cache)") } else { String::new() };
        writeln!(err, "CSpell: Files checked: {}{cached_text}{skipped_text}, Issues found: {issues} in {} file{}{error_text}.", done - skipped, with_issues.len(), s(with_issues.len()))?;
        if !shown_errors.is_empty() && issues > 5 {
            writeln!(err, "{LINE}\nErrors:")?;
            for e in &shown_errors {
                writeln!(err, "{}", paint.red(e))?;
            }
        }
        if cli.show_perf_summary {
            writeln!(err, "{LINE}\nPerformance Summary:")?;
            for (name, n) in [("Processed", looked_at.0 - cached), ("Skipped  ", looked_at.1), ("Cached   ", cached)] {
                writeln!(err, "  Files {name} : {n:>11}")?;
            }
            // Files are checked at the same time, so that the work takes longer than the run.
            let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
            for (name, t) in [("Setup Time     ", ms(ready)), ("Checking Time  ", ms(checked - ready)), ("Work of all CPUs", busy), ("Total Time     ", ms(started.elapsed()))] {
                writeln!(err, "  {name:<16}: {t:>9.2}ms")?;
            }
        }
    }
    let totals = report::Totals { files: done, names: with_issues, issues, errors, cached, skipped };
    for j in json {
        j.finish(&totals, Path::new(&root), &mut out, &mut err)?;
    }
    err.flush()?;
    let refused = scripts.map_or(Ok(false), |s| s.finish(&report::result(&totals), &mut out))?;
    out.flush()?;
    if cli.verbose > 0 || cli.show_perf_summary || cli.common.flag.iter().any(|f| f.split(':').next() == Some("timer")) {
        writeln!(err, "Elapsed Time: {:.2}ms", started.elapsed().as_secs_f64() * 1000.0)?;
    }
    let failed = if errors > 0 || refused {
        true
    } else if !cli.no_must_find_files && done <= skipped {
        if !cli.silent {
            let text = if skipped > 0 { format!(" ({skipped} skipped)") } else { String::new() };
            writeln!(err, "No files found to check{text}.")?;
        }
        true
    } else {
        issues > 0 && !cli.no_exit_code
    };
    err.flush()?;
    // Leaves the dictionaries to the system instead of freeing them one by one.
    std::process::exit(failed as i32)
}

/// Without arguments, cspell checks the `files` of the configuration.
fn has_files_setting(root: &str) -> bool {
    let mut loader = config::Loader::new(None, root);
    let dir = Path::new(paths::bare(root));
    loader.search(dir, &[]).is_some_and(|f| !loader.load(&f).files.is_empty())
}

