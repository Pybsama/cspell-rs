//! Finds the files to check.
use crate::paths::{self, PathText};
use crate::config::read_plain;
use crate::filetypes;
use crate::glob::{CWD, GlobDef, Matcher, Options, Partial, Pattern, Rooted, dir, fixed_base, from_def, from_text, in_folder, normalize, percent_decode, relative};
use anyhow::{Result, bail};
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// `.gitignore` rules that apply below a folder.
#[derive(Clone, Default)]
struct Chain(Vec<Arc<Matcher>>);

impl Chain {
    fn ignored(&self, path: &str) -> bool {
        self.0.iter().any(|m| m.matches(path))
    }
}

pub struct GitIgnore {
    roots: Vec<String>,
    known: Mutex<FxHashMap<PathBuf, Chain>>,
}

pub fn is_repo(dir: &Path) -> bool {
    dir.join(".git").symlink_metadata().is_ok()
}

fn submodules(repo: &Path) -> Vec<PathBuf> {
    let mut inside = false;
    let mut out = vec![];
    for line in read_plain(&repo.join(".gitmodules")).unwrap_or_default().lines().map(str::trim) {
        if line.starts_with('[') {
            inside = line.to_lowercase().starts_with("[submodule");
        } else if inside && let Some(v) = line.strip_prefix("path").and_then(|r| r.trim_start().strip_prefix('=')) {
            out.push(normalize(&repo.join(v.trim().trim_matches('"'))));
        }
    }
    out
}

impl GitIgnore {
    pub fn new(roots: Option<Vec<PathBuf>>, cwd: &str) -> GitIgnore {
        let mut roots = roots.unwrap_or_default();
        if roots.is_empty() {
            let cwd = Path::new(cwd);
            roots.push(cwd.ancestors().find(|d| is_repo(d)).unwrap_or(cwd).to_owned());
        }
        let mut roots: Vec<String> = roots.iter().map(|r| dir(&r.text(), cwd)).collect();
        roots.sort_by_key(String::len);
        GitIgnore { roots, known: Default::default() }
    }

    fn chain(&self, folder: &Path) -> Chain {
        if let Some(c) = self.known.lock().unwrap().get(folder) {
            return c.clone();
        }
        let name = dir(&folder.text(), "/");
        let root = self.roots.iter().rev().find(|r| name.starts_with(*r));
        let parent = folder.parent().filter(|_| root.is_none_or(|r| *r != name));
        let mut chain = Chain::default();
        if let Some(parent) = parent {
            if !is_repo(folder) {
                chain = self.chain(parent);
            } else if root.is_some() {
                // A nested repository is ignored with its folder, unless it is a submodule.
                let outer = self.chain(parent);
                let hidden = outer.0.iter().any(|m| m.matches_folder(&folder.text()));
                let repo = parent.ancestors().find(|d| is_repo(d));
                if hidden && !repo.is_some_and(|r| !outer.ignored(&r.text()) && submodules(r).iter().any(|s| s == folder)) {
                    self.known.lock().unwrap().insert(folder.to_owned(), outer.clone());
                    return outer;
                }
            }
        }
        if let Ok(text) = read_plain(&folder.join(".gitignore")) {
            let globs: Vec<GlobDef> = text
                .split('\n')
                .map(|l| l.strip_suffix('\r').unwrap_or(l))
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(|l| GlobDef { glob: l.to_owned(), root: Some(name.clone()), source: None })
                .collect();
            chain.0.push(Arc::new(Matcher::excluding(&globs, &name, "/", true)));
        }
        self.known.lock().unwrap().insert(folder.to_owned(), chain.clone());
        chain
    }

    pub fn ignored(&self, path: &str) -> bool {
        self.chain(Path::new(path).parent().unwrap_or(Path::new("/"))).ignored(path)
    }

    fn folder_ignored(&self, path: &str) -> bool {
        let folder = Path::new(path);
        // A nested repository has rules of its own.
        !is_repo(folder) && self.chain(folder).0.iter().any(|m| m.matches_folder(path))
    }
}

pub struct Request {
    pub root: String,
    pub cwd: String,
    pub globs: Vec<String>,
    pub config_files: Vec<GlobDef>,
    pub excludes: Vec<String>,
    pub ignore_paths: Vec<GlobDef>,
    pub preset_git: bool,
    pub preset_worktrees: bool,
    /// Given with `--file` or `--file-list`.
    pub files: Option<Vec<PathBuf>>,
    pub dot: Option<bool>,
    pub gitignore: Option<GitIgnore>,
    /// Take the files of `files` even if they are excluded.
    pub force: bool,
    /// Follow links when looking for files.
    pub links: bool,
    pub verbose: u8,
}

#[derive(Default)]
pub struct Selection {
    pub files: Vec<PathBuf>,
    pub skipped: usize,
    pub nothing_requested: bool,
    pub warnings: Vec<String>,
    /// What `--verbose` shows about the search.
    pub notes: Vec<String>,
    /// Globs of the files to check and to leave out, as they are used.
    pub globs: [Vec<String>; 2],
}

/// Path behind `stdin://` in the name of a text that is read from standard input.
pub fn stdin_path(name: &str) -> Option<&str> {
    name.strip_prefix("stdin://")
}

/// File given as `stdin`, `stdin://<path>` or `file://<path>`. `root` ends with a slash.
pub fn named_file(name: &str, root: &str) -> Option<PathBuf> {
    if name == "stdin" {
        return Some("stdin:///".into());
    }
    if let Some(path) = stdin_path(name) {
        let path = percent_decode(path).unwrap_or_else(|| path.to_owned());
        let path = paths::from_address(&path);
        let full = if path.trim_matches('/').is_empty() { root.to_owned() } else { normalize(&Path::new(root).join(path)).text().into_owned() };
        return Some(format!("stdin://{full}").into());
    }
    name.strip_prefix("file://").map(|p| normalize(&Path::new(root).join(paths::from_address(&percent_decode(p).unwrap_or_else(|| p.to_owned())))))
}

fn split_exclude(text: &str) -> Vec<String> {
    let (mut out, mut cur, mut chars) = (vec![], String::new(), text.chars().peekable());
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&' ') => cur.extend(chars.next()),
            '\\' => {
                cur.push(c);
                cur.extend(chars.next());
            }
            c if c.is_whitespace() => out.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    out.push(cur);
    out.retain(|g| !g.is_empty());
    out
}

/// Turns a folder into a glob for everything inside.
fn folder_to_glob(glob: &str, root: &str) -> Option<String> {
    let special = glob.contains(['(', ')', '*', '?', '[', '{', '}']) || glob.contains("://");
    let is_dir = !special && normalize(&Path::new(root).join(glob)).is_dir();
    is_dir.then(|| in_folder(&paths::slashes(glob), "**"))
}

/// Work trees of this repository that live below the root.
fn nested_worktrees(root: &str) -> Vec<String> {
    let read = |p: &Path, base: &Path| read_plain(p).ok().map(|t| normalize(&base.join(t.trim().trim_start_matches("gitdir:").trim())));
    let Some(repo) = Path::new(root).ancestors().find(|d| is_repo(d)) else { return vec![] };
    let dot = repo.join(".git");
    let git = if dot.is_dir() { Some(dot) } else { read(&dot, repo) };
    let Some(git) = git else { return vec![] };
    let common = read(&git.join("commondir"), &git).unwrap_or(git);
    std::fs::read_dir(common.join("worktrees"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| read(&e.path().join("gitdir"), &e.path())?.parent().map(|p| dir(&p.text(), "/")))
        .filter(|p| p.starts_with(root) && p != root)
        .collect()
}

struct Walk<'a> {
    root: &'a str,
    include: Vec<Pattern>,
    partial: Partial,
    exclude: &'a Matcher,
    git: Option<&'a GitIgnore>,
    links: bool,
    broken: Mutex<Vec<PathBuf>>,
}

impl Walk<'_> {
    /// `behind` holds the real places of the links that led here.
    fn folder(&self, path: &Path, behind: &[PathBuf]) -> Vec<PathBuf> {
        let entries: Vec<_> = std::fs::read_dir(path).into_iter().flatten().flatten().collect();
        let mut out = vec![];
        let mut folders = vec![];
        for e in entries {
            let Ok(mut kind) = e.file_type() else { continue };
            let p = e.path();
            if p.to_str().is_none() {
                continue;
            }
            let text = &*p.text();
            let rel = relative(self.root, text);
            let mut behind = behind.to_vec();
            if self.links && kind.is_symlink() {
                let Ok(m) = p.metadata() else {
                    if self.include.iter().any(|g| g.matches(&rel)) {
                        self.broken.lock().unwrap().push(p);
                    }
                    continue;
                };
                kind = m.file_type();
                if kind.is_dir() {
                    let Ok(real) = paths::real(&p) else { continue };
                    // A link back to where the search came from has no end.
                    if behind.iter().any(|b| b.starts_with(&real) || real.starts_with(b)) {
                        continue;
                    }
                    behind.push(real);
                }
            }
            if kind.is_dir() {
                if self.partial.may_contain(&rel) && !self.exclude.matches_folder(text) && !self.git.is_some_and(|g| g.folder_ignored(text)) {
                    folders.push((p, behind));
                }
            } else if kind.is_file() && self.include.iter().any(|g| g.matches(&rel)) {
                out.push(p);
            }
        }
        out.par_extend(folders.par_iter().flat_map_iter(|(f, behind)| self.folder(f, behind)));
        out
    }
}

/// True when a folder between the root and the path, or the path itself, is a link.
pub fn through_link(root: &str, path: &Path) -> bool {
    let is_link = |p: &Path| p.symlink_metadata().is_ok_and(|m| m.is_symlink());
    if !path.starts_with(root) {
        return is_link(path);
    }
    path.ancestors().take_while(|p| p.starts_with(root) && *p != Path::new(paths::bare(root))).any(is_link)
}

pub fn select(req: &Request) -> Result<Selection> {
    let root = dir(&req.root, "/");
    let o = |dot, nested| Options { root: &root, cwd: &req.cwd, dot, nested, extend: true };
    let mut warnings = vec![];
    let mut notes = vec![];

    let (named, globs): (Vec<&String>, Vec<&String>) = req.globs.iter().partition(|g| named_file(g, &root).is_some());
    let named: Vec<PathBuf> = named.iter().filter_map(|g| named_file(g, &root)).collect();
    let from_config = req.globs.is_empty();
    let rooted: Vec<Rooted> = if from_config {
        let to_folder = |g: &GlobDef| {
            let base = g.root.as_deref().unwrap_or(&root).replace(CWD, &req.cwd);
            folder_to_glob(&g.glob, &base).map_or_else(|| g.clone(), |glob| GlobDef { glob, ..g.clone() })
        };
        req.config_files.iter().map(|g| from_def(&to_folder(g), &root)).collect()
    } else {
        globs.iter().map(|g| from_text(&folder_to_glob(g, &root).unwrap_or_else(|| g.to_string()), &root)).collect()
    };
    let all = Matcher::new(&rooted, &o(false, false)).to_root;
    let (negative, include): (Vec<String>, Vec<String>) = all.into_iter().partition(|g| g.starts_with('!'));
    if include.is_empty() && named.is_empty() && req.files.is_none() {
        return Ok(Selection { nothing_requested: true, warnings, ..Default::default() });
    }
    let mut shown = [include.clone(), negative.iter().map(|g| g[1..].to_owned()).collect()];

    let mut exclude: Vec<Rooted> = vec![];
    let mut refused = vec![];
    let mut sources: Vec<(String, String)> = vec![];
    let mut add = |glob: &str, r: Rooted, source: &str| {
        if glob.starts_with('!') {
            refused.push(glob.to_owned());
        } else {
            exclude.push(r);
            sources.push((glob.to_owned(), source.to_owned()));
        }
    };
    for g in &req.ignore_paths {
        add(&g.glob, from_def(g, &root), g.source.as_deref().unwrap_or("undefined"));
    }
    if req.preset_git {
        for g in ["/**/.git/!(*MSG|EDIT_DESCRIPTION|worktrees)", "/**/.git/worktrees/*/!(*MSG|EDIT_DESCRIPTION)"] {
            add(g, Rooted { glob: g.to_owned(), root: root.clone(), global: false }, "ignorePathPresets.git");
        }
    }
    if req.preset_worktrees {
        for w in nested_worktrees(&root) {
            add("/**", Rooted { glob: "/**".into(), root: w, global: false }, "ignorePathPresets.nestedWorktrees");
        }
    }
    for g in &negative {
        add(&g[1..], from_text(&g[1..], &root), "undefined");
    }
    let cli: Vec<String> = req.excludes.iter().flat_map(|e| split_exclude(e)).collect();
    let cli = if cli.is_empty() { vec!["node_modules/**".to_owned()] } else { cli };
    for g in &cli {
        add(g, Rooted { glob: g.clone(), root: root.clone(), global: g.trim_start_matches('!').starts_with("**") }, "command line");
    }
    let cli_globs: Vec<Rooted> = cli.iter().map(|g| Rooted { glob: g.clone(), root: root.clone(), global: g.starts_with("**") }).collect();
    shown[1].extend(Matcher::new(&cli_globs, &o(true, true)).to_root);
    // Shown in their normalised form.
    let refused_cli: Vec<Rooted> = cli.iter().filter_map(|g| g.strip_prefix('!')).map(|g| Rooted { glob: g.to_owned(), root: root.clone(), global: g.starts_with("**") }).collect();
    refused.truncate(refused.len() - refused_cli.len());
    refused.extend(Matcher::new(&refused_cli, &o(true, true)).to_root.iter().map(|g| format!("!{g}")));
    if !refused.is_empty() {
        warnings.push(format!("Negative glob exclusions are not supported: {}", refused.join(", ")));
    }
    if req.verbose > 1 {
        let mut lines: Vec<String> = vec![];
        for line in sources.iter().map(|(g, s)| format!("Glob: {g} from {s}")) {
            if !lines.contains(&line) {
                lines.push(line);
            }
        }
        notes.push(format!("Exclusion Globs: \n    {}\n", lines.join("\n    ")));
    }
    let exclude = Matcher::new(&exclude, &o(true, true));
    let keep = |p: &PathBuf| {
        let text = p.text();
        if req.force && req.files.is_some() {
            return !filetypes::is_binary(&filetypes::language_ids(stdin_path(&text).unwrap_or(&text)));
        }
        if let Some(path) = stdin_path(&text) {
            // cspell takes the whole address for a path below the root.
            return !filetypes::is_binary(&filetypes::language_ids(path)) && !exclude.matches(&format!("{root}stdin:{path}"));
        }
        !filetypes::is_binary(&filetypes::language_ids(&text)) && !exclude.matches(&text) && !req.gitignore.as_ref().is_some_and(|g| g.ignored(&text))
    };

    if let Some(files) = &req.files {
        let globs: Vec<Rooted> = if from_config {
            req.config_files.iter().map(|g| Rooted { glob: g.glob.clone(), root: g.root.clone().unwrap_or(root.clone()), global: g.glob.starts_with("**") }).collect()
        } else {
            let text = |g: &String| if g == "." { "/**".to_owned() } else { g.clone() };
            req.globs.iter().map(text).map(|glob| Rooted { global: glob.trim_start_matches('!').starts_with("**"), glob, root: root.clone() }).collect()
        };
        let filter = Matcher::new(&globs, &o(req.dot.unwrap_or(false), false));
        let files: Vec<&PathBuf> = files.iter().collect();
        let mut seen = files.len();
        let mut out = vec![];
        for f in files {
            if (!globs.is_empty() && !(req.force && from_config)) && !filter.matches(stdin_path(&f.text()).unwrap_or(&f.text())) {
                continue;
            }
            if keep(f) {
                out.push(f.clone());
            } else if let Some(i) = exclude.culprit(&f.text()).filter(|_| req.verbose > 0) {
                notes.push(format!("Excluded File: {}; Excluded by {} from {}", relative(&root, &f.text()), sources[i].0, sources[i].1));
            }
        }
        seen -= out.len();
        return Ok(Selection { files: out, skipped: seen, nothing_requested: false, warnings, notes, globs: shown });
    }

    let dot = req.dot.unwrap_or(false);
    let (blocked, include): (Vec<String>, Vec<String>) = include.into_iter().partition(|g| !req.links && through_link(&root, &normalize(&Path::new(&root).join(fixed_base(g)))));
    if req.verbose > 0 {
        notes.extend(blocked.iter().map(|g| format!("Glob not searched: \"{g}\" goes through a symbolic link.")));
    }
    let walk = Walk {
        root: &root,
        include: include.iter().map(|g| Pattern::new(g, dot)).collect(),
        partial: Partial::new(&include, dot),
        exclude: &exclude,
        git: req.gitignore.as_ref(),
        links: req.links,
        broken: Default::default(),
    };
    let mut bases: Vec<PathBuf> = vec![];
    let mut files: Vec<PathBuf> = vec![];
    for g in &include {
        let base = fixed_base(g);
        let full = normalize(&Path::new(&root).join(&base));
        if base == *g {
            if full.is_file() {
                files.push(full);
            } else if req.links && full.is_symlink() && !full.exists() {
                walk.broken.lock().unwrap().push(full);
            }
        } else if full.is_dir() {
            bases.push(full);
        }
    }
    bases.sort();
    bases.dedup();
    let tops: Vec<PathBuf> = bases.iter().filter(|b| !bases.iter().any(|o| o != *b && b.starts_with(o))).cloned().collect();
    files.par_extend(tops.par_iter().flat_map_iter(|b| walk.folder(b, &[])));
    let mut files: Vec<PathBuf> = files.into_par_iter().filter(|f| keep(f)).collect();
    sort_like_node(&mut files)?;
    files.dedup();
    if req.verbose > 0 {
        let mut broken: Vec<PathBuf> = walk.broken.into_inner().unwrap().into_iter().filter(|f| keep(f)).collect();
        sort_like_node(&mut broken)?;
        broken.dedup();
        notes.extend(broken.iter().map(|b| format!("Broken symbolic link skipped: \"{}\".", relative(&root, &b.text()))));
    }
    files.splice(0..0, named.into_iter().filter(|f| keep(f)));
    Ok(Selection { files, skipped: 0, nothing_requested: false, warnings, notes, globs: shown })
}

/// Order of `new Intl.Collator('en')`.
fn sort_like_node(files: &mut [PathBuf]) -> Result<()> {
    let Ok(collator) = icu_collator::Collator::try_new(icu_locale_core::locale!("en").into(), Default::default()) else {
        bail!("Missing collation data");
    };
    files.par_sort_by(|a, b| collator.compare(&a.text(), &b.text()));
    Ok(())
}
