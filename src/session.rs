//! What the command line and the editor share: configuration of each folder, and the check of one file.
use crate::paths::{self, PathText};
use crate::check::{Checker, FileConfig, Prepared, Problem};
use crate::config::{self, Loader};
use crate::files::stdin_path;
use crate::filetypes;
use crate::glob::{self, Matcher};
use crate::settings::{self, Settings};
use anyhow::{Result, bail};
use rustc_hash::FxHashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Default)]
pub struct Setup {
    /// Folder that configuration globs are relative to when they do not say so.
    pub glob_root: Option<String>,
    /// Configuration files given by name; the search is only for files without them.
    pub named: Vec<String>,
    pub stops: Vec<(PathBuf, bool)>,
    pub extra: Settings,
}

impl Setup {
    /// Without named files, `CSPELL_CONFIG_PATH` can name one.
    pub fn new(named: &[String]) -> Setup {
        let env = std::env::var("CSPELL_CONFIG_PATH").ok().filter(|p| named.is_empty() && !p.is_empty());
        Setup { named: named.iter().cloned().chain(env).collect(), ..Default::default() }
    }
}

/// Configuration of a run: the main settings, and one configuration for each folder.
pub struct Session {
    pub root: String,
    pub cwd: String,
    pub main: Settings,
    pub configs: Vec<FileConfig>,
    /// Configuration file of each item of `configs`.
    pub files: Vec<Option<PathBuf>>,
    /// Configuration files of the main settings.
    pub used: Vec<PathBuf>,
    pub loader: Loader,
    stops: Vec<(PathBuf, bool)>,
    defaults: Settings,
    /// Mistakes in the settings of the user for all projects.
    pub global_errors: Vec<String>,
    by_file: FxHashMap<Option<PathBuf>, usize>,
}

impl Session {
    /// `root` ends with a slash.
    pub fn new(root: &str, cwd: &str, setup: Setup) -> Session {
        let Setup { glob_root, named, mut stops, extra } = setup;
        let mut loader = Loader::new(glob_root, cwd);
        let root_path = PathBuf::from(paths::bare(root));
        let mut main = Settings::default();
        let mut found = false;
        let mut used = vec![];
        for (i, c) in named.iter().enumerate() {
            let path = settings::resolve_path(c, Path::new(cwd));
            let s = loader.load(&path);
            used.push(path);
            if i == 0 { main = (*s).clone() } else { main.merge(&s) }
        }
        if named.is_empty()
            && let Some(file) = loader.search(&root_path, &stops)
        {
            found = true;
            main = (*loader.load(&file)).clone();
            used.push(file);
        } else if named.is_empty()
            && let Some(file) = std::env::var_os("CSPELL_DEFAULT_CONFIG_PATH").map(|p| Path::new(cwd).join(p)).filter(|p| p.is_file())
        {
            main = (*loader.load(&file)).clone();
            used.push(file);
        }
        if !found && !stops.iter().any(|(s, _)| root_path.starts_with(s)) {
            stops.push((root_path, true));
            loader.reset_search();
        }
        main.merge(&extra);
        let mut defaults = if main.load_default_configuration == Some(false) { config::basic_settings() } else { config::default_settings() };
        let mut global_errors = vec![];
        if let Some((file, _)) = config::global_file() {
            let mut global = (*loader.load(&file)).clone();
            global_errors = std::mem::take(&mut global.errors);
            defaults.merge(&global);
        }
        Session { root: root.to_owned(), cwd: cwd.to_owned(), main, configs: vec![], files: vec![], used, loader, stops, defaults, global_errors, by_file: Default::default() }
    }

    /// Settings for a text that is not in a file.
    pub fn settings(&self) -> Settings {
        let mut s = self.defaults.clone();
        s.merge(&self.main);
        s
    }

    /// Configuration file used for the files of a folder.
    pub fn config_file(&mut self, folder: &Path) -> Option<PathBuf> {
        if self.main.no_config_search == Some(true) { None } else { self.loader.search(folder, &self.stops) }
    }

    /// Index in `configs` of the configuration of a folder, or of a text that is not in a folder.
    pub fn folder(&mut self, folder: Option<&Path>) -> usize {
        let file = folder.and_then(|f| self.config_file(f));
        if let Some(i) = self.by_file.get(&file) {
            return *i;
        }
        let mut own = self.main.clone();
        let ignore = match &file {
            Some(path) => {
                let local = self.loader.load(path);
                own.merge(&local);
                local.ignore_paths.clone()
            }
            None if self.main.no_config_search == Some(true) => vec![],
            None => self.main.ignore_paths.clone(),
        };
        let mut settings = self.defaults.clone();
        settings.merge(&own);
        let extend = settings.override_globs_match_files_only != Some(true);
        let matcher = |globs: &[glob::GlobDef], extend| Matcher::excluding(globs, &self.root, &self.cwd, extend);
        let overrides = settings.overrides.iter().map(|o| matcher(&o.filename, extend)).collect();
        let id = self.configs.len();
        self.configs.push(FileConfig { id, settings, overrides, ignore: matcher(&ignore, true) });
        self.files.push(file.clone());
        self.by_file.insert(file, id);
        id
    }
}

/// `sizeToNumber`
pub fn parse_size(text: &str) -> Result<u64> {
    let t = text.to_lowercase();
    let split = t.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(t.len());
    let Ok(number) = t[..split].parse::<f64>() else { bail!("Invalid size.") };
    let unit = match &t[split..] {
        "" | "b" => 1u64,
        "k" | "kb" => 1 << 10,
        "m" | "mb" => 1 << 20,
        "g" | "gb" => 1 << 30,
        u if u.chars().all(|c| c.is_ascii_lowercase()) => bail!("Unknown units. Valid units are: B, K, KB, M, MB, G, GB."),
        _ => bail!("Invalid size."),
    };
    Ok((number * unit as f64) as u64)
}

pub fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `isIgnoredByPresets`
fn is_git_file(rel: &str) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    let message = |n: &str| n.ends_with("MSG") || n == "EDIT_DESCRIPTION";
    if parts.last() == Some(&".git") {
        return true;
    }
    let Some(i) = parts.iter().position(|p| *p == ".git") else { return false };
    match parts[i + 1] {
        "worktrees" => parts.get(i + 3).is_some_and(|p| !message(p)),
        p => !message(p),
    }
}

#[derive(Default)]
pub struct FileResult {
    pub problems: Vec<Problem>,
    pub processed: bool,
    pub reason: Option<String>,
    pub errors: Vec<String>,
    pub config_errors: Vec<String>,
    /// Settings the text was checked with.
    pub prepared: Option<Arc<Prepared>>,
    pub unknown_words: Option<String>,
    pub validate_directives: Option<bool>,
    /// Kept when the linter is told to.
    pub text: Option<String>,
    /// Of the bytes that were read.
    pub hash: Option<u64>,
    pub cached: bool,
}

/// Where the text of a file comes from.
pub enum Input<'a> {
    Disk,
    Bytes(Vec<u8>),
    /// Text that is open in an editor. The language is used when the name says nothing about the type.
    Open { text: &'a str, language_id: &'a str },
}

#[derive(Default)]
pub struct Linter {
    pub root: String,
    pub checker: Checker,
    pub preset_git: bool,
    pub max_file_size: Option<u64>,
    pub must_find_files: bool,
    /// Letters of context to keep around a problem.
    pub context: Option<usize>,
    pub keep_text: bool,
    /// Keep the problems that the settings hide.
    pub keep_hidden: bool,
    pub hash: Option<fn(&[u8]) -> u64>,
    /// `None` leaves it to the configuration.
    pub validate_directives: Option<bool>,
    /// Check files that the configuration leaves out.
    pub force: bool,
    /// Do everything but the check.
    pub skip_validation: bool,
}

impl Linter {
    pub fn check(&self, path: &Path, config: &FileConfig, input: Input) -> FileResult {
        let mut r = FileResult::default();
        self.check_into(path, config, input, &mut r);
        r
    }

    fn check_into(&self, path: &Path, config: &FileConfig, input: Input, r: &mut FileResult) {
        let full = path.text();
        let name = stdin_path(&full).unwrap_or(&full);
        let shown = paths::native(name);
        let mut skip = |reason: &str| r.reason = Some(reason.to_owned());
        let mut ids = filetypes::language_ids(name);
        let maybe_binary = ids.is_empty() && self.checker.language_id.is_none();
        if let Input::Open { language_id, .. } = input
            && ids.is_empty()
        {
            ids.push(language_id.to_owned());
        }
        if filetypes::is_binary(&ids) {
            return skip("Binary file.");
        }
        if self.preset_git && !self.force && name.strip_prefix(&self.root).is_some_and(is_git_file) {
            return skip("Excluded by ignorePathPresets.");
        }
        if !self.force && config.ignore.matches(name) {
            return skip("Excluded by ignorePaths.");
        }
        let base = self.checker.prepare(config, name, &ids);
        if !self.force && !base.0.enabled {
            return skip("Excluded by overrides or languageSettings.");
        }
        r.config_errors = base.0.errors.clone();
        if let Some(e) = config.settings.errors.first() {
            r.errors.push(format!("Failed to process \"{shown}\" {e}"));
            r.config_errors.splice(0..0, config.settings.errors.iter().map(|e| format!("Configuration {e}")));
            return;
        }
        let limit = match (self.max_file_size, &base.0.max_file_size) {
            (Some(n), _) => Some(n),
            (None, Some(text)) => match parse_size(text) {
                Ok(n) => Some(n),
                Err(e) => return r.errors.push(format!("Failed to process \"{shown}\" Error: {e}")),
            },
            _ => None,
        };
        let size = || match &input {
            Input::Disk => path.metadata().map_or(0, |m| m.len()),
            Input::Bytes(b) => b.len() as u64,
            Input::Open { text, .. } => text.len() as u64,
        };
        if let Some(n) = limit.filter(|n| *n > 0 && size() > *n) {
            return skip(&format!("File exceeded max file size of {}", thousands(n)));
        }
        let read;
        let text = match input {
            Input::Open { text, .. } => text,
            Input::Disk | Input::Bytes(_) => {
                let bytes = match if let Input::Bytes(b) = input { Ok(b) } else { std::fs::read(path) } {
                    Ok(b) => b,
                    Err(_) if path.is_dir() => return,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        if self.must_find_files {
                            r.errors.push(format!("Linter: File not found: \"{shown}\""));
                        }
                        return;
                    }
                    Err(e) => return r.errors.push(format!("Linter: Failed to read \"{shown}\": {e}")),
                };
                r.hash = self.hash.map(|f| f(&bytes));
                read = match config::decode(bytes) {
                    Ok(t) => t,
                    Err(e) => return r.errors.push(format!("Linter: Failed to read \"{shown}\": {e}")),
                };
                &read
            }
        };
        if maybe_binary && text.chars().take(1024).any(|c| c == '\0') {
            return;
        }
        r.processed = true;
        if self.skip_validation {
            return;
        }
        let (problems, prepared) = self.checker.check(config, &base, text, self.context);
        if let Some(e) = &prepared.failure {
            r.processed = false;
            return r.errors.push(format!("Failed to process \"{shown}\" Error: {e}"));
        }
        r.problems = problems;
        r.validate_directives = self.validate_directives.or(prepared.validate_directives);
        if r.validate_directives == Some(true) {
            prepared.directives(text, self.context, &mut r.problems);
        }
        r.config_errors = prepared.errors.clone();
        let keep: fn(&Problem) -> bool = match prepared.unknown_words.as_deref() {
            Some("report-common-typos") => |p| p.directive || p.flagged || p.fixed(),
            Some("report-simple") => |p| p.directive || p.flagged || !p.fixes.is_empty(),
            Some("report-flagged") => |p| p.directive || p.flagged,
            _ => |_| true,
        };
        r.unknown_words = prepared.unknown_words.clone();
        r.problems.iter_mut().for_each(|p| p.reported = keep(p));
        if !self.keep_hidden {
            r.problems.retain(|p| p.reported);
        }
        r.prepared = Some(prepared);
        r.text = self.keep_text.then(|| text.to_owned());
    }
}
