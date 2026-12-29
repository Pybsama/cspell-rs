//! Language server on standard input and output: `cspell-rs lsp`.
use crate::paths::{self, PathText};
use crate::check::{self, Prepared, Problem};
use crate::config;
use crate::edit;
use crate::files::{self, GitIgnore};
use crate::glob;
use crate::session::{Linter, Input, Session, Setup};
use crate::settings::Source;
use crate::uni::len16;
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::{Value, json};
use std::io::{BufRead, Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

/// Time without typing before a text is checked again, and the longest time to wait.
const PAUSE: Duration = Duration::from_millis(80);
const LONGEST_PAUSE: Duration = Duration::from_millis(500);
const SOURCE: &str = "cspell-rs";
const ADD_WORD: &str = "cspell-rs.addWord";

fn read_message(input: &mut impl BufRead) -> std::io::Result<Option<Vec<u8>>> {
    let mut length = None;
    loop {
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let line = line.trim_end();
        if line.is_empty() {
            match length.take() {
                Some(n) => {
                    let mut body = vec![];
                    // Grows with the data, a wrong length does not reserve memory.
                    let read = input.take(n).read_to_end(&mut body)? as u64;
                    return Ok((read == n).then_some(body));
                }
                None => continue,
            }
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse::<u64>().ok();
        }
    }
}

fn send(message: Value) {
    let body = message.to_string();
    let mut out = std::io::stdout().lock();
    // The reader ends the server when the editor is gone.
    let _ = write!(out, "Content-Length: {}\r\n\r\n{body}", body.len()).and_then(|()| out.flush());
}

fn notify(method: &str, params: Value) {
    send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
}

fn log(text: &str) {
    notify("window/logMessage", json!({ "type": 3, "message": text }));
}

fn path_of(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path = glob::percent_decode(&rest[rest.find('/')?..])?;
    if cfg!(windows) && !rest.starts_with('/') {
        let share = format!("//{}{path}", &rest[..rest.find('/')?]);
        paths::allow_network(&share);
        return Some(glob::normalize(Path::new(&share)));
    }
    Some(glob::normalize(Path::new(paths::from_address(&path))))
}

fn uri_of(path: &Path) -> String {
    let mut out = String::from("file://");
    let path = path.text();
    let mut rest = paths::in_address(&path);
    if rest != path && rest.starts_with('/') {
        // As VS Code writes it.
        out += &format!("/{}%3A", path[..1].to_lowercase());
        rest = path[2..].to_owned();
    }
    for b in rest.bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) { out.push(b as char) } else { out += &format!("%{b:02X}") }
    }
    out
}

/// Byte offset of a position. Places behind the end of a line or text move to the end.
fn offset(text: &str, position: &Value) -> usize {
    let number = |k: &str| position[k].as_u64().unwrap_or(0) as usize;
    let start = Lines::new(text).nth(number("line")).unwrap_or(text.len());
    let mut left = number("character");
    for (i, c) in text[start..].char_indices() {
        if left < c.len_utf16() || c == '\n' || c == '\r' {
            return start + i;
        }
        left -= c.len_utf16();
    }
    text.len()
}

/// Starts of lines, which end with `\n`, `\r\n` or `\r`.
struct Lines<'a> {
    text: &'a [u8],
    next: Option<usize>,
}

impl<'a> Lines<'a> {
    fn new(text: &'a str) -> Self {
        Lines { text: text.as_bytes(), next: Some(0) }
    }
}

impl Iterator for Lines<'_> {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        let start = self.next?;
        self.next = memchr::memchr2(b'\n', b'\r', &self.text[start..]).map(|i| {
            let end = start + i;
            end + if self.text[end] == b'\r' && self.text.get(end + 1) == Some(&b'\n') { 2 } else { 1 }
        });
        Some(start)
    }
}

/// An unknown word with its place in the text.
struct Mark {
    word: String,
    flagged: bool,
    directive: bool,
    /// Better words, and whether they are known fixes.
    fixes: Vec<(String, bool)>,
    line: usize,
    from: usize,
    to: usize,
    /// The word is in the text as it is shown, so it can be replaced.
    exact: bool,
}

impl Mark {
    fn all(text: &str, problems: Vec<Problem>) -> Vec<Mark> {
        let mut lines = Lines::new(text).enumerate().peekable();
        let mut at = (0, 0);
        problems
            .into_iter()
            .map(|p| {
                while let Some(next) = lines.next_if(|l| l.1 <= p.start) {
                    at = next;
                }
                let from = len16(&text[at.1..p.start]);
                let exact = text[p.start..].starts_with(&p.text);
                Mark { line: at.0, from, to: from + if exact { len16(&p.text) } else { p.len }, exact, word: p.text, flagged: p.flagged, directive: p.directive, fixes: if p.directive { &p.suggestions } else { &p.fixes }.iter().map(|f| (f.shown().to_owned(), f.fix)).collect() }
            })
            .collect()
    }

    fn range(&self) -> Value {
        json!({ "start": { "line": self.line, "character": self.from }, "end": { "line": self.line, "character": self.to } })
    }

    fn diagnostic(&self, severity: u8) -> Value {
        let kind = if self.flagged { "Forbidden" } else { "Unknown" };
        let fixes: Vec<&str> = self.fixes.iter().filter(|f| f.1).map(|f| &*f.0).collect();
        let fix = if fixes.is_empty() { String::new() } else { format!(" fix: ({})", fixes.join(", ")) };
        json!({ "range": self.range(), "severity": severity, "source": SOURCE, "message": if self.directive { format!("Unknown CSpell directive ({})", self.word) } else { format!("{kind} word ({}){fix}", self.word) } })
    }

    fn touches(&self, range: &Value) -> bool {
        let get = |end: &str| (range[end]["line"].as_u64().unwrap_or(0) as usize, range[end]["character"].as_u64().unwrap_or(0) as usize);
        get("start") <= (self.line, self.to) && (self.line, self.from) <= get("end")
    }
}

struct Document {
    text: String,
    version: Value,
    language_id: String,
    path: PathBuf,
    is_file: bool,
    /// First change since the last check.
    changed: Option<Instant>,
    due: Instant,
    marks: Vec<Mark>,
    prepared: Option<Arc<Prepared>>,
    suggestions: FxHashMap<String, Vec<(String, bool)>>,
}

/// Configuration and dictionaries of one workspace folder.
struct Workspace {
    session: Session,
    linter: Linter,
    request: files::Request,
    /// Whether the rules of the folder select a file.
    selected: FxHashMap<PathBuf, bool>,
}

impl Workspace {
    fn new(root: &str) -> Workspace {
        let cwd = paths::bare(root);
        let glob_root = std::env::var("CSPELL_GLOB_ROOT").ok().filter(|r| !r.is_empty());
        let session = Session::new(root, cwd, Setup { glob_root, ..Default::default() });
        let main = &session.main;
        let request = files::Request {
            root: root.to_owned(),
            cwd: cwd.to_owned(),
            globs: vec![],
            config_files: main.files.clone(),
            excludes: vec![],
            ignore_paths: main.ignore_paths.clone(),
            preset_git: main.preset_git != Some(false),
            preset_worktrees: main.preset_worktrees != Some(false),
            files: None,
            dot: main.enable_glob_dot,
            gitignore: main.use_gitignore.unwrap_or(false).then(|| GitIgnore::new(main.gitignore_root.clone(), cwd)),
            force: false,
            links: false,
            verbose: 0,
        };
        let linter = Linter { root: root.to_owned(), preset_git: request.preset_git, ..Default::default() };
        Workspace { session, linter, request, selected: Default::default() }
    }

    fn selects(&mut self, path: &Path) -> bool {
        if let Some(known) = self.selected.get(path) {
            return *known;
        }
        self.request.files = Some(vec![path.to_owned()]);
        let yes = files::select(&self.request).is_ok_and(|s| !s.files.is_empty());
        self.selected.insert(path.to_owned(), yes);
        yes
    }

    /// Files that change the result when they change.
    fn sources(&self) -> impl Iterator<Item = PathBuf> {
        let lists = self.session.configs.iter().map(|c| &c.settings).chain([&self.session.main]).flat_map(|s| &s.dictionary_definitions);
        let lists = lists.filter_map(|d| if let Source::File(p) = &d.source { Some(p) } else { None });
        self.session.loader.loaded().chain(lists).cloned()
    }
}

struct Server {
    documents: FxHashMap<String, Document>,
    folders: Vec<PathBuf>,
    workspaces: FxHashMap<String, Workspace>,
    severity: u8,
    suggestions: usize,
    /// The editor can watch files, and files outside of its folders.
    can_watch: (bool, bool),
    /// Files watched besides the usual names.
    watched: Vec<PathBuf>,
    /// Messages shown since the last change of the configuration.
    told: FxHashSet<String>,
    reload: bool,
    next_id: u64,
    stopping: bool,
}

/// Failed request: code and message.
type Failure = (i32, String);

impl Server {
    fn request(&mut self, method: &str, params: Value) {
        self.next_id += 1;
        send(json!({ "jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params }));
    }

    fn tell(&mut self, text: &str) {
        if self.told.insert(text.to_owned()) {
            notify("window/showMessage", json!({ "type": 2, "message": format!("cspell-rs: {text}") }));
        }
    }

    fn configure(&mut self, settings: &Value) {
        match settings["diagnosticLevel"].as_str().map(str::to_lowercase).as_deref() {
            Some("error") => self.severity = 1,
            Some("warning") => self.severity = 2,
            Some("information") => self.severity = 3,
            Some("hint") => self.severity = 4,
            _ => {}
        }
        if let Some(n) = settings["numSuggestions"].as_u64() {
            self.suggestions = n.min(100) as usize;
        }
    }

    fn initialize(&mut self, params: &Value) -> Value {
        let folders: Vec<&str> = params["workspaceFolders"].as_array().into_iter().flatten().filter_map(|f| f["uri"].as_str()).collect();
        self.folders = folders.into_iter().chain(params["rootUri"].as_str().filter(|_| !params["workspaceFolders"].is_array())).filter_map(path_of).collect();
        let watch = &params["capabilities"]["workspace"]["didChangeWatchedFiles"];
        self.can_watch = (watch["dynamicRegistration"] == true, watch["relativePatternSupport"] == true);
        self.configure(&params["initializationOptions"]);
        json!({
            "capabilities": {
                "textDocumentSync": { "openClose": true, "change": 2, "save": true },
                "codeActionProvider": { "codeActionKinds": ["quickfix"] },
                "executeCommandProvider": { "commands": [ADD_WORD] },
                "workspace": { "workspaceFolders": { "supported": true, "changeNotifications": true } },
            },
            "serverInfo": { "name": "cspell-rs", "version": env!("CARGO_PKG_VERSION") },
        })
    }

    /// Asks the editor to report changes of configuration files and dictionaries.
    fn watch(&mut self) {
        if !self.can_watch.0 {
            return;
        }
        let mut names: Vec<String> = config::search_places().iter().filter_map(|p| p.rsplit('/').next().map(str::to_owned)).collect();
        names.push(".gitignore".to_owned());
        names.sort();
        names.dedup();
        let mut watchers = vec![json!({ "globPattern": format!("**/{{{}}}", names.join(",")) })];
        for p in &self.watched {
            let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else { continue };
            // Letters with a meaning in globs match themselves in brackets.
            let name: String = name.to_string_lossy().chars().map(|c| if "*?[]{}".contains(c) { '?' } else { c }).collect();
            watchers.push(json!({ "globPattern": if self.can_watch.1 { json!({ "baseUri": uri_of(dir), "pattern": name }) } else { json!(format!("**/{name}")) } }));
        }
        let registration = json!({ "id": "cspell-rs-files", "method": "workspace/didChangeWatchedFiles", "registerOptions": { "watchers": watchers } });
        self.request("client/registerCapability", json!({ "registrations": [registration] }));
    }

    fn watch_sources(&mut self) {
        let names: FxHashSet<String> = config::search_places().iter().filter_map(|p| p.rsplit('/').next().map(str::to_owned)).collect();
        let inside = |p: &Path| self.folders.iter().any(|f| p.starts_with(f)) && p.file_name().is_some_and(|n| names.contains(&*n.to_string_lossy()));
        let mut list: Vec<PathBuf> = self.workspaces.values().flat_map(Workspace::sources).filter(|p| !inside(p)).collect();
        list.sort();
        list.dedup();
        if list == self.watched {
            return;
        }
        self.watched = list;
        if self.can_watch.0 {
            self.request("client/unregisterCapability", json!({ "unregisterations": [{ "id": "cspell-rs-files", "method": "workspace/didChangeWatchedFiles" }] }));
            self.watch();
        }
    }

    /// Folder whose configuration applies to a file: the innermost workspace folder, or the folder of the file.
    fn root_of(&self, path: &Path) -> String {
        let folder = self.folders.iter().filter(|f| path.starts_with(f)).max_by_key(|f| f.as_os_str().len());
        glob::dir(&folder.map_or_else(|| path.parent().unwrap_or(Path::new("/")), |f| f.as_path()).text(), "/")
    }

    fn check(&mut self, uri: &str) {
        let Some(doc) = self.documents.get(uri) else { return };
        let root = self.root_of(&doc.path);
        let workspace = self.workspaces.entry(root).or_insert_with_key(|r| Workspace::new(r));
        let mut result = None;
        if !doc.is_file || workspace.selects(&doc.path) {
            let config = workspace.session.folder(Some(doc.path.parent().unwrap_or(Path::new("/"))));
            let config = &workspace.session.configs[config];
            result = Some(workspace.linter.check(&doc.path, config, Input::Open { text: &doc.text, language_id: &doc.language_id }));
        }
        let unsupported: Vec<String> = workspace.session.main.unsupported.iter().map(|u| format!("Setting \"{u}\" is not supported and has no effect.")).collect();
        for u in unsupported {
            if self.told.insert(u.clone()) {
                log(&u);
            }
        }
        let doc = self.documents.get_mut(uri).unwrap();
        doc.changed = None;
        let result = result.unwrap_or_default();
        doc.marks = Mark::all(&doc.text, result.problems);
        if !matches!((&doc.prepared, &result.prepared), (Some(a), Some(b)) if Arc::ptr_eq(a, b)) {
            doc.suggestions.clear();
        }
        doc.prepared = result.prepared;
        let list: Vec<Value> = doc.marks.iter().map(|m| m.diagnostic(self.severity)).collect();
        notify("textDocument/publishDiagnostics", json!({ "uri": uri, "version": doc.version, "diagnostics": list }));
        for e in result.config_errors.iter().chain(&result.errors) {
            self.tell(e);
        }
    }

    /// Checks the texts that are due, or one text right away.
    fn check_due(&mut self, now: Option<&str>) {
        if self.reload && now.is_none() {
            self.reload = false;
            self.workspaces.clear();
            self.told.clear();
            check::forget_words();
            for d in self.documents.values_mut() {
                d.changed = Some(Instant::now());
                d.due = Instant::now();
                d.prepared = None;
            }
        }
        let time = Instant::now();
        let due: Vec<String> = self.documents.iter().filter(|(u, d)| d.changed.is_some() && now.map_or(d.due <= time, |n| *u == n)).map(|(u, _)| u.clone()).collect();
        for uri in &due {
            if catch_unwind(AssertUnwindSafe(|| self.check(uri))).is_err() {
                log(&format!("Failed to check {uri}"));
                self.workspaces.clear();
                if let Some(d) = self.documents.get_mut(uri) {
                    d.changed = None;
                    d.marks.clear();
                }
            }
        }
        if !due.is_empty() {
            self.watch_sources();
        }
    }

    /// Where a word can be added: file, whether it is a word list, and whether it exists.
    fn targets(&mut self, path: &Path, flagged: bool) -> Vec<(PathBuf, bool)> {
        let root = self.root_of(path);
        let Some(w) = self.workspaces.get_mut(&root) else { return vec![] };
        let folder = path.parent().unwrap_or(Path::new("/"));
        let config = w.session.folder(Some(folder));
        let mut out = vec![];
        if !flagged {
            let settings = &w.session.configs[config].settings;
            for d in settings.dictionary_definitions.iter().filter(|d| d.add_words && "SW".contains(d.file_type) && settings.dictionaries.contains(&d.name)) {
                if let Source::File(p) = &d.source
                    && !out.iter().any(|(o, _)| o == p)
                {
                    out.push((p.clone(), true));
                }
            }
        }
        out.push((w.session.config_file(folder).unwrap_or_else(|| Path::new(&root).join("cspell.json")), false));
        out
    }

    fn code_actions(&mut self, params: &Value) -> Value {
        let uri = params["textDocument"]["uri"].as_str().unwrap_or("").to_owned();
        let wanted = |k: &Value| k.as_str().is_some_and(|k| k.is_empty() || k == "quickfix");
        if params["context"]["only"].as_array().is_some_and(|o| !o.iter().any(wanted)) {
            return json!([]);
        }
        self.check_due(Some(&uri));
        let severity = self.severity;
        let Some(doc) = self.documents.get_mut(&uri) else { return json!([]) };
        let mut actions = vec![];
        let mut words: Vec<(String, bool, Value)> = vec![];
        for m in doc.marks.iter().filter(|m| m.touches(&params["range"])).take(5) {
            let diagnostic = m.diagnostic(severity);
            if m.exact {
                let mut list: Vec<(String, bool)> = m.fixes.clone();
                if let Some(p) = doc.prepared.as_ref().filter(|_| !m.directive) {
                    let more = doc.suggestions.entry(m.word.clone()).or_insert_with(|| p.suggest(&m.word, self.suggestions).iter().map(|s| (s.shown().to_owned(), s.fix)).collect());
                    list.extend(more.iter().filter(|s| !m.fixes.iter().any(|f| f.0 == s.0)).cloned());
                }
                let only_fix = list.iter().filter(|s| s.1).count() == 1;
                for (word, fix) in list {
                    let edit = json!({ "changes": { &uri: [{ "range": m.range(), "newText": word }] } });
                    actions.push(json!({ "title": format!("Change to \"{word}\""), "kind": "quickfix", "diagnostics": [diagnostic], "isPreferred": fix && only_fix, "edit": edit }));
                }
            }
            if !m.directive && !words.iter().any(|w| w.0 == m.word) {
                words.push((m.word.clone(), m.flagged, diagnostic));
            }
        }
        let path = doc.path.clone();
        for (word, flagged, diagnostic) in words {
            for (file, list) in self.targets(&path, flagged) {
                // A configuration can name any file, so files elsewhere are shown with their path.
                // A new file has no real place yet, its folder has.
                let folder = |p: &Path| Some(paths::real(p.parent()?).ok()?.join(p.file_name()?));
                let real = |p: &Path| paths::real(p).ok().or_else(|| folder(p)).unwrap_or_else(|| p.to_owned());
                let target = real(&file);
                let inside = target.starts_with(real(Path::new(&self.root_of(&path))));
                let name = if inside { file.file_name().unwrap_or_default().to_string_lossy() } else { target.show().into() };
                let title = if flagged { format!("Ignore \"{word}\" in {name}") } else { format!("Add \"{word}\" to {name}") };
                let argument = json!({ "word": word, "file": file, "list": list, "ignore": flagged });
                let command = json!({ "title": title, "command": ADD_WORD, "arguments": [argument] });
                actions.push(json!({ "title": title, "kind": "quickfix", "diagnostics": [diagnostic], "command": command }));
            }
        }
        Value::Array(actions)
    }

    fn add_word(&mut self, argument: &Value) -> Result<(), String> {
        let (Some(word), Some(file)) = (argument["word"].as_str(), argument["file"].as_str()) else { return Err("Missing word or file".to_owned()) };
        let path = PathBuf::from(file);
        if config::read_file(&path).is_ok_and(|b| String::from_utf8(b).is_err()) {
            return Err(format!("Could not change {file}: it is not UTF-8 text"));
        }
        let saved = match config::read_text(&path) {
            Ok(t) => Some(t),
            Err(_) if !path.exists() => None,
            Err(e) => return Err(format!("Could not read {file}: {e}")),
        };
        // Changes that are not saved yet must not be lost.
        let open = self.documents.iter().find(|(_, d)| d.is_file && d.path == path).map(|(u, d)| (u.clone(), d.text.clone()));
        let unsaved = open.filter(|(_, t)| Some(t) != saved.as_ref());
        let text = unsaved.as_ref().map(|u| &u.1).or(saved.as_ref());
        let new = if argument["list"] == true {
            edit::add_to_list(text.map_or("", String::as_str), word)
        } else {
            let key = if argument["ignore"] == true { "ignoreWords" } else { "words" };
            let empty = if matches!(path.extension().and_then(|e| e.to_str()), Some("yaml" | "yml" | "toml")) { "" } else { "{\n  \"version\": \"0.2\"\n}\n" };
            edit::add_to_config(&path, text.map_or(empty, String::as_str), key, word).map_err(|e| e.to_string())?
        };
        if let Some((uri, text)) = unsaved {
            let lines = Lines::new(&text).count();
            let all = json!({ "start": { "line": 0, "character": 0 }, "end": { "line": lines, "character": 0 } });
            self.request("workspace/applyEdit", json!({ "label": format!("Add \"{word}\""), "edit": { "changes": { uri: [{ "range": all, "newText": new }] } } }));
            return Ok(());
        }
        std::fs::write(&path, new).map_err(|e| format!("Could not write {file}: {e}"))?;
        self.reload = true;
        Ok(())
    }

    fn answer(&mut self, method: &str, params: &Value) -> Result<Value, Failure> {
        match method {
            "initialize" => Ok(self.initialize(params)),
            "shutdown" => {
                self.stopping = true;
                Ok(Value::Null)
            }
            "textDocument/codeAction" => Ok(self.code_actions(params)),
            "workspace/executeCommand" if params["command"] == ADD_WORD => match self.add_word(&params["arguments"][0]) {
                Ok(()) => Ok(Value::Null),
                Err(e) => {
                    notify("window/showMessage", json!({ "type": 1, "message": format!("cspell-rs: {e}") }));
                    Err((-32803, e))
                }
            },
            _ => Err((-32601, format!("Unknown request {method}"))),
        }
    }

    fn note(&mut self, method: &str, params: &Value) {
        let document = &params["textDocument"];
        let uri = document["uri"].as_str().unwrap_or("");
        match method {
            "initialized" => self.watch(),
            "textDocument/didOpen" => {
                let file = path_of(uri);
                let is_file = file.is_some();
                let path = file.unwrap_or_else(|| {
                    let name = uri.rsplit([':', '/']).next().filter(|n| !n.is_empty()).unwrap_or("untitled");
                    self.folders.first().map_or_else(std::env::temp_dir, PathBuf::clone).join(name)
                });
                let now = Instant::now();
                let doc = Document {
                    text: document["text"].as_str().unwrap_or("").to_owned(),
                    version: document["version"].clone(),
                    language_id: document["languageId"].as_str().unwrap_or("").to_owned(),
                    path,
                    is_file,
                    changed: Some(now),
                    due: now,
                    marks: vec![],
                    prepared: None,
                    suggestions: Default::default(),
                };
                self.documents.insert(uri.to_owned(), doc);
            }
            "textDocument/didChange" => {
                let Some(d) = self.documents.get_mut(uri) else { return };
                for c in params["contentChanges"].as_array().into_iter().flatten() {
                    let new = c["text"].as_str().unwrap_or("");
                    if c["range"].is_object() {
                        let start = offset(&d.text, &c["range"]["start"]);
                        let end = offset(&d.text, &c["range"]["end"]).max(start);
                        d.text.replace_range(start..end, new);
                    } else {
                        d.text = new.to_owned();
                    }
                }
                d.version = document["version"].clone();
                let first = *d.changed.get_or_insert_with(Instant::now);
                d.due = (Instant::now() + PAUSE).min(first + LONGEST_PAUSE);
            }
            "textDocument/didClose" => {
                if self.documents.remove(uri).is_some() {
                    notify("textDocument/publishDiagnostics", json!({ "uri": uri, "diagnostics": [] }));
                }
            }
            "textDocument/didSave" => {
                let Some(path) = path_of(uri) else { return };
                self.reload |= self.watched.contains(&path) || self.workspaces.values().any(|w| w.sources().any(|s| s == path));
            }
            "workspace/didChangeWatchedFiles" => self.reload = true,
            "workspace/didChangeConfiguration" => {
                self.configure(&params["settings"]["cspell-rs"]);
                self.reload = true;
            }
            "workspace/didChangeWorkspaceFolders" => {
                let list = |k: &str| -> Vec<PathBuf> { params["event"][k].as_array().into_iter().flatten().filter_map(|f| path_of(f["uri"].as_str()?)).collect() };
                let removed = list("removed");
                self.folders.retain(|f| !removed.contains(f));
                self.folders.extend(list("added"));
                self.reload = true;
            }
            _ => {}
        }
    }

    fn wait(&self) -> Duration {
        let next = self.documents.values().filter(|d| d.changed.is_some()).map(|d| d.due).min();
        if self.reload { Duration::ZERO } else { next.map_or(Duration::from_secs(3600), |d| d.saturating_duration_since(Instant::now())) }
    }
}

pub fn serve() -> ExitCode {
    std::panic::set_hook(Box::new(|info| eprintln!("cspell-rs: {info}")));
    let (tx, rx) = mpsc::channel::<Value>();
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        while let Ok(Some(body)) = read_message(&mut input) {
            match serde_json::from_slice(&body) {
                Ok(v) => {
                    if tx.send(v).is_err() {
                        break;
                    }
                }
                Err(e) => send(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": e.to_string() } })),
            }
        }
        // The editor is gone; a check that takes long must not keep the process alive.
        drop(tx);
        std::thread::sleep(Duration::from_secs(3));
        std::process::exit(1);
    });
    let mut server = Server {
        documents: Default::default(),
        folders: vec![],
        workspaces: Default::default(),
        severity: 3,
        suggestions: 8,
        can_watch: (false, false),
        watched: vec![],
        told: Default::default(),
        reload: false,
        next_id: 0,
        stopping: false,
    };
    let mut ready = false;
    loop {
        // Everything that already arrived comes before the next check.
        let message = match rx.try_recv() {
            Ok(m) => Some(m),
            Err(_) => match rx.recv_timeout(server.wait()) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return ExitCode::from(!server.stopping as u8),
            },
        };
        let Some(message) = message else {
            server.check_due(None);
            continue;
        };
        let Some(method) = message["method"].as_str() else { continue };
        if method == "exit" {
            return ExitCode::from(!server.stopping as u8);
        }
        let Some(id) = message.get("id") else {
            if ready {
                server.note(method, &message["params"]);
            }
            continue;
        };
        let answer = if ready || method == "initialize" {
            catch_unwind(AssertUnwindSafe(|| server.answer(method, &message["params"]))).unwrap_or_else(|_| Err((-32603, "Internal error".to_owned())))
        } else {
            Err((-32002, "The server is not initialized".to_owned()))
        };
        ready |= method == "initialize";
        send(match answer {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err((code, message)) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions() {
        let text = "a😀b\r\nc\rd\n";
        let at = |line: u32, character: u32| offset(text, &json!({ "line": line, "character": character }));
        assert_eq!([at(0, 0), at(0, 1), at(0, 3), at(0, 4), at(0, 99)], [0, 1, 5, 6, 6]);
        assert_eq!([at(1, 0), at(1, 5), at(2, 0), at(3, 0), at(9, 9)], [8, 9, 10, 12, 12]);
        assert_eq!(at(0, 2), 1);
    }

    #[test]
    fn uris() {
        let path = Path::new("/a b/é#%.txt");
        assert_eq!(uri_of(path), "file:///a%20b/%C3%A9%23%25.txt");
        assert_eq!(path_of(&uri_of(path)).as_deref(), Some(path));
        assert_eq!(path_of("untitled:Untitled-1"), None);
        assert_eq!(path_of("file:///a%zz").as_deref(), Some(Path::new("/a%zz")));
    }

    #[cfg(windows)]
    #[test]
    fn uris_with_drives() {
        for uri in ["file:///c%3A/a%20b", "file:///C:/a%20b"] {
            assert_eq!(uri_of(&path_of(uri).unwrap()), "file:///c%3A/a%20b");
            assert_eq!(path_of(uri).unwrap().text(), "C:/a b");
        }
    }
}
