//! The report of `@cspell/cspell-json-reporter`, and safe places for files that a run writes.
use crate::paths::{in_address, real};
use crate::check::{self, Problem};
use crate::dict::Suggestion;
use crate::files::{is_repo, stdin_path};
use crate::session::FileResult;
use crate::uni::len16;
use anyhow::{Result, bail};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};

/// Start of every report.
const START: &[u8] = b"{\n    \"issues\": [";

pub struct Json {
    out: String,
    verbose: bool,
    pub progress: bool,
    issues: Vec<Value>,
    info: Vec<Value>,
    debug: Vec<Value>,
    with_debug: bool,
    errors: Vec<Value>,
    steps: Vec<Value>,
}

/// Totals of a run.
#[derive(Default)]
pub struct Totals {
    pub files: usize,
    pub names: Vec<String>,
    pub issues: usize,
    pub errors: usize,
    pub cached: usize,
    pub skipped: usize,
}

/// One finished file.
pub struct Step<'a> {
    pub number: usize,
    /// `None` while the list of files is still being read.
    pub total: Option<usize>,
    pub path: &'a str,
    pub cwd: &'a str,
    pub ms: f64,
    pub issues: usize,
    pub errors: usize,
}

/// Address of a file as cspell writes it. Text without a name gets the current folder.
pub fn address(path: &str, cwd: &str) -> String {
    let (mut out, path) = match stdin_path(path) {
        Some("/") => (format!("stdin://{}", in_address(cwd)), "/".to_owned()),
        Some(p) => ("stdin://".to_owned(), in_address(p)),
        None => ("file://".to_owned(), in_address(path)),
    };
    for c in path.chars() {
        if c == '?' {
            out += "%3f";
        } else if c.is_ascii_graphic() && !"\"#%<>[\\]^`{|}".contains(c) {
            out.push(c);
        } else {
            c.encode_utf8(&mut [0; 4]).bytes().for_each(|b| out += &format!("%{b:02X}"));
        }
    }
    out
}

fn list(sugs: &[Suggestion], out: &mut Map<String, Value>) {
    let full = |s: &Suggestion| {
        let mut o = Map::new();
        o.insert("word".into(), json!(s.word));
        s.adjusted.iter().for_each(|a| drop(o.insert("wordAdjustedToMatchCase".into(), json!(a))));
        s.fix.then(|| o.insert("isPreferred".into(), json!(true)));
        Value::Object(o)
    };
    out.insert("suggestions".into(), sugs.iter().map(|s| json!(s.word)).collect());
    out.insert("suggestionsEx".into(), sugs.iter().map(full).collect());
}

/// Place of a problem, counted in UTF-16 units.
struct Place {
    offset: usize,
    line: Value,
    context: Option<Value>,
}

fn places(text: &str, problems: &[Problem], context: Option<usize>) -> Vec<Place> {
    let end = |from: usize| memchr::memchr(b'\n', &text.as_bytes()[from..]).map_or(text.len(), |i| from + i + 1);
    let mut line = (0, end(0));
    let (mut line16, mut at, mut at16) = (0, 0, 0);
    let mut out = vec![];
    for p in problems {
        while line.1 <= p.start && line.1 < text.len() {
            line16 = at16 + len16(&text[at..line.1]);
            (at, at16) = (line.1, line16);
            line = (line.1, end(line.1));
        }
        at16 += len16(&text[at..p.start]);
        at = p.start;
        let context = context.map(|n| {
            let (left, _, right) = check::around(text, line.0, p.start, (len16(&p.text), p.len), n);
            json!({ "text": text[left..right], "offset": at16 - len16(&text[left..p.start]) })
        });
        out.push(Place { offset: at16, line: json!({ "text": text[line.0..line.1], "offset": line16 }), context });
    }
    out
}

/// The problems of a file as reporters get them.
pub struct Issues<'a> {
    uri: String,
    r: &'a FileResult,
    places: Vec<Place>,
    with_suggestions: bool,
}

impl<'a> Issues<'a> {
    pub fn new(step: &Step, r: &'a FileResult, context: Option<usize>, with_suggestions: bool) -> Issues<'a> {
        Issues { uri: address(step.path, step.cwd), r, places: places(r.text.as_deref().unwrap_or(""), &r.problems, context), with_suggestions }
    }

    /// All problems, also those that are not reported.
    pub fn all(&self, in_progress: bool) -> Vec<Value> {
        self.r.problems.iter().zip(&self.places).map(|(p, place)| self.show(p, place, in_progress)).collect()
    }

    /// The order of the keys is the one of cspell.
    fn show(&self, p: &Problem, place: &Place, in_progress: bool) -> Value {
        let (r, uri, with_suggestions) = (self.r, &self.uri, self.with_suggestions);
        let mut o = Map::new();
        if p.directive {
            let context = place.context.clone().or_else(|| (!in_progress).then(|| place.line.clone()));
            list(&p.suggestions, &mut o);
            let order: &[&str] = if r.cached {
                &["uri", "text", "offset", "row", "col", "line", "suggestions", "suggestionsEx", "issueType", "message", "context"]
            } else {
                &["text", "offset", "message", "line", "issueType", "suggestions", "suggestionsEx", "row", "col", "uri", "context"]
            };
            let value = |k: &str| {
                Some(match k {
                    "uri" => json!(uri),
                    "text" => json!(p.text),
                    "offset" => json!(place.offset),
                    "row" => json!(p.row),
                    "col" => json!(p.col),
                    "line" => place.line.clone(),
                    "issueType" => json!(1),
                    "message" => json!("Unknown CSpell directive"),
                    "context" => context.clone()?,
                    k => o.get(k)?.clone(),
                })
            };
            return Value::Object(order.iter().filter_map(|k| Some(((*k).to_owned(), value(k)?))).collect());
        }
        let (any, fixes) = (!p.fixes.is_empty(), p.fixed());
        let first: &[&str] = if r.cached { &["uri", "text", "offset", "length", "row", "col", "line"] } else { &["text", "offset", "line", "length"] };
        for k in first {
            let v = match *k {
                "uri" => json!(uri),
                "text" => json!(p.text),
                "offset" => json!(place.offset),
                "length" => json!(p.len),
                "row" => json!(p.row),
                "col" => json!(p.col),
                _ => place.line.clone(),
            };
            o.insert((*k).into(), v);
        }
        let mut put = |k: &str, v: Option<Value>| v.map(|v| o.insert(k.into(), v));
        let (preferred, simple) = ((fixes || in_progress).then(|| json!(fixes)), (any || in_progress && r.unknown_words.as_deref() == Some("report-simple")).then(|| json!(any)));
        if r.cached {
            put("context", place.context.clone().filter(|_| in_progress));
        } else if in_progress {
            put("hasPreferredSuggestions", preferred.clone());
            put("hasSimpleSuggestions", simple.clone());
        }
        put("isFlagged", Some(json!(p.flagged)));
        put("isFound", (!r.cached && (!p.flagged || p.split)).then(|| json!(false)));
        if with_suggestions {
            list(&p.suggestions, &mut o);
        } else if any {
            list(&p.fixes, &mut o);
        }
        let mut put = |k: &str, v: Option<Value>| v.map(|v| o.insert(k.into(), v));
        if !r.cached {
            put("row", Some(json!(p.row)));
            put("col", Some(json!(p.col)));
            put("uri", Some(json!(uri)));
        }
        if !in_progress {
            put("hasPreferredSuggestions", preferred);
            put("hasSimpleSuggestions", simple);
            put("context", Some(place.context.clone().unwrap_or_else(|| place.line.clone())));
        } else if r.cached {
            put("hasSimpleSuggestions", simple);
            put("hasPreferredSuggestions", preferred);
        } else {
            put("context", place.context.clone());
        }
        Value::Object(o)
    }
}

/// `ProgressFileBegin`
pub fn begin(step: &Step) -> Value {
    json!({ "type": "ProgressFileBegin", "fileNum": step.number, "fileCount": step.total.unwrap_or(step.number - 1), "filename": crate::paths::native(step.path) })
}

/// `ProgressFileComplete`
pub fn end(step: &Step, r: &FileResult, issues: Vec<Value>) -> Value {
    let mut o = Map::new();
    let mut put = |k: &str, v: Value| o.insert(k.into(), v);
    put("type", json!("ProgressFileComplete"));
    put("fileNum", json!(step.number));
    put("fileCount", json!(step.total.unwrap_or(step.number)));
    put("filename", json!(crate::paths::native(step.path)));
    put("elapsedTimeMs", json!(step.ms));
    put("processed", json!(r.processed));
    r.reason.iter().for_each(|t| drop(put("skippedReason", json!(t))));
    put("numErrors", json!(if step.issues > 0 { step.issues } else { step.errors }));
    r.cached.then(|| put("cached", json!(true)));
    put("issues", Value::Array(issues));
    if r.reason.is_none() {
        put("reportIssueOptions", {
            let mut o = Map::new();
            r.unknown_words.iter().for_each(|w| drop(o.insert("unknownWords".into(), json!(w))));
            r.validate_directives.iter().for_each(|v| drop(o.insert("validateDirectives".into(), json!(v))));
            Value::Object(o)
        });
    }
    Value::Object(o)
}

/// Message and reason of an error.
pub fn split_error(text: &str) -> (&str, &str) {
    if let Some(reason) = text.strip_prefix("Linter Error: ") {
        return ("Linter", reason);
    }
    let end = |mark: &str| text.find(mark).map(|i| i + 1);
    let split = if text.starts_with("Linter:") {
        7
    } else if text.starts_with("Configuration ") {
        13
    } else {
        end(") ").filter(|_| text.starts_with("Dictionary Error")).or_else(|| end("\" ")).unwrap_or(text.len())
    };
    (&text[..split], text[split..].trim_start())
}

/// Totals as reporters get them.
pub fn result(t: &Totals) -> Value {
    json!({ "files": t.files, "filesWithIssues": t.names, "issues": t.issues, "errors": t.errors, "cachedFiles": t.cached, "skippedFiles": t.skipped })
}

impl Json {
    pub fn new(settings: &Value) -> Result<Json> {
        const NAME: &str = "Failed to load reporter @cspell/cspell-json-reporter: cspell-json-reporter settings";
        if !settings.is_null() && !settings.is_object() {
            bail!("{NAME} must be an object");
        }
        let flag = |key: &str| match &settings[key] {
            Value::Null => Ok(false),
            Value::Bool(b) => Ok(*b),
            _ => bail!("{NAME}.{key} must be a boolean"),
        };
        let out = match &settings["outFile"] {
            Value::Null => String::new(),
            Value::String(s) => s.clone(),
            _ => bail!("{NAME}.outFile must be a string"),
        };
        Ok(Json { out, verbose: flag("verbose")?, progress: flag("progress")?, issues: vec![], info: vec![], debug: vec![], with_debug: flag("debug")?, errors: vec![], steps: vec![] })
    }

    pub fn info(&mut self, text: &str, kind: &str) {
        self.info.push(json!({ "message": text, "msgType": kind }));
    }

    pub fn debug(&mut self, text: &str) {
        self.debug.extend(self.with_debug.then(|| json!({ "message": text })));
    }

    /// cspell leaves out the reason; it is added here as `error.message`.
    pub fn error(&mut self, text: &str) {
        let (message, reason) = split_error(text);
        self.errors.push(json!({ "message": message, "error": { "message": reason } }));
    }

    pub fn file(&mut self, step: &Step, r: &FileResult, issues: &Issues) {
        if self.progress {
            self.steps.push(begin(step));
            self.steps.push(end(step, r, issues.all(true)));
        }
        self.issues.extend(r.problems.iter().zip(&issues.places).filter(|p| p.0.reported).map(|(p, place)| issues.show(p, place, false)));
    }

    /// Writes the report, see `inside` for the place of a file.
    pub fn finish(self, t: &Totals, root: &Path, stdout: &mut dyn std::io::Write, stderr: &mut dyn std::io::Write) -> Result<()> {
        let info: Vec<Value> = self.info.into_iter().filter(|i| self.verbose || i["msgType"] != "Info").collect();
        let result = result(t);
        let report = json!({ "issues": self.issues, "info": info, "debug": self.debug, "error": self.errors, "progress": self.steps, "result": result });
        let mut text = vec![];
        report.serialize(&mut serde_json::Serializer::with_formatter(&mut text, serde_json::ser::PrettyFormatter::with_indent(b"    ")))?;
        match self.out.as_str() {
            "" | "stdout" => {
                text.push(b'\n');
                stdout.write_all(&text)?;
            }
            "stderr" => {
                text.push(b'\n');
                stderr.write_all(&text)?;
            }
            file => {
                // As in cspell, an absolute path is taken from the root too.
                let path = inside(&crate::glob::normalize(&root.join(file.trim_start_matches('/'))), root);
                path.and_then(|p| replace(&p, &text, |old| old.starts_with(START))).map_err(|e| anyhow::anyhow!("Could not write the report \"{file}\": {e}"))?;
            }
        }
        Ok(())
    }
}

/// Real place of a file that a configuration names. It has to be in the project: a cloned repository must not write anywhere else.
pub fn inside(path: &Path, root: &Path) -> Result<PathBuf> {
    let home = crate::paths::home();
    let project = real(root.ancestors().take_while(|d| Some(*d) != home.as_deref()).find(|d| is_repo(d)).unwrap_or(root))?;
    let known = path.ancestors().find(|p| p.symlink_metadata().is_ok()).unwrap_or(Path::new("/"));
    // A link to nowhere has no real place.
    let place = real(known).unwrap_or_default();
    let rest = path.strip_prefix(known)?;
    let place = if rest.as_os_str().is_empty() { place } else { place.join(rest) };
    // A colon names a hidden part of a file on Windows.
    if cfg!(windows) && rest.to_string_lossy().contains(':') {
        bail!("the name has a colon");
    }
    match place.strip_prefix(&project) {
        Ok(p) if !p.components().any(|c| c.as_os_str().eq_ignore_ascii_case(".git")) => Ok(place),
        _ => bail!("the place is outside the project"),
    }
}

/// Writes a file in one step. A file with other content than `ours` is left alone.
pub fn replace(path: &Path, bytes: &[u8], ours: impl Fn(&[u8]) -> bool) -> Result<()> {
    if path.symlink_metadata().is_ok() && !crate::config::read_file(path).is_ok_and(|old| old.is_empty() || ours(&old)) {
        bail!("another file is there already");
    }
    let folder = path.parent().unwrap_or(Path::new("/"));
    std::fs::create_dir_all(folder)?;
    let part = folder.join(format!(".{}.{}.part", path.file_name().unwrap_or_default().to_string_lossy(), std::process::id()));
    let written = std::fs::OpenOptions::new().write(true).create_new(true).open(&part).and_then(|mut f| std::io::Write::write_all(&mut f, bytes)).and_then(|()| std::fs::rename(&part, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    Ok(written?)
}
