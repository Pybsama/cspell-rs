//! Results of earlier runs. A result is used again while the file, its configuration, its dictionaries and the options are the same.
use crate::paths::PathText;
use crate::check::{FileConfig, Problem, surroundings};
use crate::config::read_file;
use crate::dict::Suggestion;
use crate::glob::relative;
use crate::report::replace;
use crate::session::FileResult;
use crate::settings::{Settings, Source};
use crate::uni::len16;
use anyhow::Result;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use std::hash::Hasher;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const FIRST_LINE: &str = "{\"cspell-rs-cache\":1}";
const LARGEST: u64 = 1 << 30;

type Fix = (String, Option<String>, bool);
/// Start, row, column, length, word, flags, fixes, suggestions.
type Item = (usize, usize, usize, usize, String, u8, Vec<Fix>, Vec<Fix>);
/// Key of the settings, state of the file, `unknownWords`, problems, `false` for a binary file, and `validateDirectives`.
pub type Entry = (u64, (u64, u64), Option<String>, Vec<Item>, bool, Option<bool>);

pub struct Cache {
    file: PathBuf,
    /// Folder of the cache with a trailing slash; paths are relative to it, so that it can move with the project.
    base: String,
    metadata: bool,
    root: String,
    options: String,
    entries: FxHashMap<String, Entry>,
}

pub fn hash(bytes: &[u8]) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    h.write(bytes);
    h.finish()
}

fn is_cache(bytes: &[u8]) -> bool {
    let cspell = || bytes == b"[{}]" || bytes.starts_with(b"[{") && memchr::memmem::find(bytes, b"-1-v|r|d").is_some();
    bytes.starts_with(FIRST_LINE.as_bytes()) || cspell()
}

fn pack(list: &[Suggestion]) -> Vec<Fix> {
    list.iter().map(|s| (s.word.clone(), s.adjusted.clone(), s.fix)).collect()
}

fn unpack(list: &[Fix]) -> Vec<Suggestion> {
    list.iter().map(|(word, adjusted, fix)| Suggestion { word: word.clone(), adjusted: adjusted.clone(), fix: *fix }).collect()
}

impl Cache {
    /// `options` holds everything on the command line that can change a result.
    pub fn open(mut file: PathBuf, root: &str, metadata: bool, reset: bool, options: &str) -> Cache {
        if file.is_dir() {
            file.push(".cspellcache");
        }
        let base = crate::glob::dir(&file.parent().unwrap_or(Path::new("/")).text(), "/");
        // Builds of the same version can differ.
        let program = std::env::current_exe().and_then(|p| p.metadata()).map_or(0, |m| m.len());
        let options = format!("{} {program} {metadata} {} {options}", env!("CARGO_PKG_VERSION"), relative(&base, root));
        let entries = if reset { Default::default() } else { Cache::load(&file).unwrap_or_default() };
        Cache { file, base, metadata, root: root.trim_end_matches('/').to_owned(), options, entries }
    }

    fn load(file: &Path) -> Option<FxHashMap<String, Entry>> {
        file.metadata().ok().filter(|m| m.len() < LARGEST)?;
        let text = String::from_utf8(read_file(file).ok()?).ok()?;
        let (first, rest) = text.split_once('\n')?;
        (first == FIRST_LINE).then(|| rest.par_lines().filter_map(|l| serde_json::from_str(l).ok()).collect())
    }

    fn name(&self, path: &Path) -> String {
        relative(&self.base, &path.text())
    }

    /// Key of a configuration: the files it was read from, its dictionaries and the folders of its globs.
    pub fn key(&self, config: &FileConfig, known: &mut FxHashMap<PathBuf, u64>) -> u64 {
        fn dictionaries<'a>(s: &'a Settings, out: &mut Vec<&'a PathBuf>) {
            out.extend(s.dictionary_definitions.iter().filter_map(|d| if let Source::File(p) = &d.source { Some(p) } else { None }));
            s.language_settings.iter().for_each(|l| dictionaries(&l.settings, out));
            s.overrides.iter().for_each(|o| dictionaries(&o.settings, out));
        }
        let mut files: Vec<&PathBuf> = config.settings.sources.iter().collect();
        dictionaries(&config.settings, &mut files);
        let mut key = self.options.clone();
        for f in files {
            let content = *known.entry(f.clone()).or_insert_with(|| read_file(f).map_or(0, |b| hash(&b)));
            key += &format!("\n{} {content:x}", self.name(f));
        }
        let globs: Vec<_> = config.settings.overrides.iter().map(|o| &o.filename).chain([&config.settings.ignore_paths]).flatten().map(|g| (&g.glob, &g.root)).collect();
        key += &format!("\n{globs:?}{:?}", config.settings.computed);
        // The project can be in another folder next time.
        hash(if self.root.is_empty() { key } else { key.replace(&self.root, "<root>") }.as_bytes())
    }

    /// State of a file that is known before it is read.
    fn stamp(&self, path: &Path) -> Option<(u64, u64)> {
        let m = path.metadata().ok().filter(|m| self.metadata && m.is_file())?;
        let time = m.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        Some((m.len(), time.as_nanos() as u64))
    }

    /// The earlier result of a file, or its bytes if they had to be read, and its state.
    pub fn find(&self, path: &Path, key: u64, text: bool, context: Option<usize>) -> (Option<FileResult>, Option<Vec<u8>>, Option<(u64, u64)>) {
        let stamp = self.stamp(path);
        let Some(entry) = self.entries.get(&self.name(path)).filter(|e| e.0 == key) else { return (None, None, stamp) };
        if self.metadata && stamp != Some(entry.1) {
            return (None, None, stamp);
        }
        let bytes = if self.metadata && !text { None } else { path.is_file().then(|| std::fs::read(path).ok()).flatten() };
        let same = self.metadata || bytes.as_ref().is_some_and(|b| entry.1 == (hash(b), 0));
        let found = same.then(|| restore(entry, if text { bytes.clone() } else { None }, text, context)).flatten();
        (found, bytes, stamp)
    }

    pub fn entry(&self, r: &FileResult, key: u64, stamp: Option<(u64, u64)>) -> Option<Entry> {
        if r.cached || r.reason.is_some() || !r.errors.is_empty() || !r.config_errors.is_empty() {
            return None;
        }
        let state = if self.metadata { stamp? } else { (r.hash?, 0) };
        let flags = |p: &Problem| p.flagged as u8 | (p.split as u8) << 1 | (p.reported as u8) << 2 | (p.directive as u8) << 3;
        let items = r.problems.iter().map(|p| (p.start, p.row, p.col, p.len, p.text.clone(), flags(p), pack(&p.fixes), pack(&p.suggestions))).collect();
        Some((key, state, r.unknown_words.clone(), items, r.processed, r.validate_directives))
    }

    /// `seen` holds the files of this run: the new result, or `None` if there is nothing to keep.
    pub fn save(mut self, seen: Vec<(PathBuf, bool, Option<Entry>)>) -> Result<()> {
        let mut changed = false;
        let mut names = FxHashSet::default();
        for (path, cached, entry) in seen {
            let name = self.name(&path);
            names.insert(name.clone());
            match entry {
                Some(e) => {
                    self.entries.insert(name, e);
                    changed = true;
                }
                None if !cached => changed |= self.entries.remove(&name).is_some(),
                None => {}
            }
        }
        let before = self.entries.len();
        let base = Path::new(&self.base);
        self.entries.retain(|n, _| names.contains(n) || base.join(n).exists());
        if !changed && self.entries.len() == before && self.file.exists() {
            return Ok(());
        }
        let mut list: Vec<(String, Entry)> = self.entries.into_iter().collect();
        list.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let mut out = FIRST_LINE.as_bytes().to_vec();
        for e in &list {
            out.push(b'\n');
            serde_json::to_writer(&mut out, e)?;
        }
        out.push(b'\n');
        replace(&self.file, &out, is_cache)
    }
}

/// `None` if the entry does not fit the text: anyone could have changed the cache.
fn restore(entry: &Entry, bytes: Option<Vec<u8>>, with_text: bool, context: Option<usize>) -> Option<FileResult> {
    let text = if with_text { Some(crate::config::decode(bytes?).ok()?) } else { None };
    let mut problems = Vec::with_capacity(entry.3.len());
    let mut last = 0;
    for (start, row, col, len, word, flags, fixes, suggestions) in &entry.3 {
        if text.as_ref().is_some_and(|t| *start < last || *start >= t.len() || !t.is_char_boundary(*start)) {
            return None;
        }
        last = *start;
        let around = |n| text.as_ref().map(|t| surroundings(t, t[..*start].rfind('\n').map_or(0, |i| i + 1), *start, (len16(word), *len), n));
        problems.push(Problem {
            start: *start,
            row: *row,
            col: *col,
            len: *len,
            text: word.clone(),
            flagged: flags & 1 != 0,
            split: flags & 2 != 0,
            reported: flags & 4 != 0,
            directive: flags & 8 != 0,
            fixes: unpack(fixes),
            suggestions: unpack(suggestions),
            context: context.and_then(around),
        });
    }
    Some(FileResult { problems, processed: entry.4, cached: true, text, unknown_words: entry.2.clone(), validate_directives: entry.5, ..Default::default() })
}
