//! Reads configuration files written in JavaScript or TypeScript without running them: a small
//! interpreter knows what such files commonly use, and gives up on everything else. It can read
//! files, as `import` in any configuration can, but it cannot write, start programs or use the network.
use crate::paths::{self, PathText};
use crate::config::read_plain;
use crate::glob::normalize;
use crate::js_parse::{self, Expr, Func, Item, Name, Pattern, Pos, Prop, Stmt};
use crate::jsre::JsRegex;
use anyhow::{Result, anyhow, bail};
use rustc_hash::FxHashMap;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Marks a regular expression that was not written as a string.
pub const LITERAL: char = '\u{1}';
const MAX_STEPS: usize = 5_000_000;
const MAX_DEPTH: usize = 1000;

/// Arrays, objects and functions are places in `Machine`, so that nothing deep has to be freed.
#[derive(Clone, Debug)]
enum V {
    Undefined,
    Null,
    Bool(bool),
    Num(f64),
    Str(Name),
    Regex(Name, Name),
    Url(Name),
    Array(usize),
    Set(usize),
    Object(usize),
    Func(usize),
    /// A known function or module.
    Native(Name),
    /// Method of a value.
    Method(Box<V>, Name),
}

struct Scope {
    names: FxHashMap<Name, V>,
    parent: Option<usize>,
}

/// Finds the file of an `import` of a package.
pub type Resolve<'a> = &'a dyn Fn(&str, &Path) -> Option<PathBuf>;

struct Machine<'a> {
    arrays: Vec<Vec<V>>,
    objects: Vec<Vec<(Name, V)>>,
    funcs: Vec<(Rc<Func>, usize)>,
    scopes: Vec<Scope>,
    /// Values of files; `None` while a file is being read.
    modules: FxHashMap<PathBuf, Option<V>>,
    /// Files that were read.
    files: Vec<PathBuf>,
    steps: usize,
    depth: usize,
    resolve: Resolve<'a>,
    file: PathBuf,
    at: Pos,
}

enum Flow {
    Next,
    Return(V),
}

fn text(s: &str) -> V {
    V::Str(s.into())
}

fn url(path: &Path) -> String {
    let mut out = String::from("file://");
    for c in crate::paths::in_address(&path.text()).chars() {
        match c {
            '%' => out += "%25",
            ' ' => out += "%20",
            '#' => out += "%23",
            '?' => out += "%3F",
            c => out.push(c),
        }
    }
    out
}

fn from_url(text: &str) -> Option<String> {
    crate::glob::percent_decode(text.strip_prefix("file://")?).map(|p| paths::from_address(&p).to_owned())
}

fn number_text(n: f64) -> String {
    if n.is_nan() {
        "NaN".into()
    } else if n.is_infinite() {
        if n > 0.0 { "Infinity".into() } else { "-Infinity".into() }
    } else {
        format!("{}", if n == 0.0 { 0.0 } else { n })
    }
}

/// Place of `slice` and `at`, counted from the end if negative.
fn index(v: Option<&V>, len: usize, missing: usize) -> usize {
    match v {
        Some(V::Num(n)) if *n < 0.0 => (len as f64 + n).max(0.0) as usize,
        Some(V::Num(n)) => (*n as usize).min(len),
        _ => missing,
    }
}

const PATH: [&str; 10] = ["join", "resolve", "dirname", "basename", "extname", "posix", "win32", "normalize", "sep", "relative"];
const OBJECT: [&str; 6] = ["keys", "values", "entries", "assign", "fromEntries", "freeze"];
const TEXT: [&str; 22] = [
    "split", "trim", "trimStart", "trimEnd", "toLowerCase", "toUpperCase", "replace", "replaceAll", "includes", "startsWith", "endsWith", "slice", "concat",
    "repeat", "toString", "indexOf", "charAt", "substring", "padStart", "padEnd", "at", "valueOf",
];
const LIST: [&str; 25] = [
    "map", "filter", "flatMap", "flat", "concat", "join", "slice", "includes", "push", "unshift", "sort", "toSorted", "reverse", "toReversed", "find", "some",
    "every", "forEach", "indexOf", "reduce", "at", "keys", "entries", "values", "toString",
];

impl Machine<'_> {
    fn fail<T>(&self, reason: impl std::fmt::Display) -> Result<T> {
        bail!("{reason}")
    }

    /// Counts work, so that every file ends.
    fn work(&mut self, n: usize) -> Result<()> {
        self.steps += 1 + n;
        if self.steps > MAX_STEPS { self.fail("it needs too much work") } else { Ok(()) }
    }

    fn list(&mut self, items: Vec<V>) -> Result<V> {
        self.work(items.len())?;
        self.arrays.push(items);
        Ok(V::Array(self.arrays.len() - 1))
    }

    fn object(&mut self, items: Vec<(Name, V)>) -> Result<V> {
        self.work(items.len())?;
        self.objects.push(items);
        Ok(V::Object(self.objects.len() - 1))
    }

    fn string(&mut self, s: String) -> Result<V> {
        self.work(s.len() / 16)?;
        Ok(V::Str(s.into()))
    }

    fn scope(&mut self, parent: Option<usize>) -> usize {
        self.scopes.push(Scope { names: Default::default(), parent });
        self.scopes.len() - 1
    }

    fn find(&self, mut scope: usize, name: &str) -> Option<usize> {
        loop {
            if self.scopes[scope].names.contains_key(name) {
                return Some(scope);
            }
            scope = self.scopes[scope].parent?;
        }
    }

    fn truth(&self, v: &V) -> bool {
        match v {
            V::Undefined | V::Null => false,
            V::Bool(b) => *b,
            V::Num(n) => *n != 0.0 && !n.is_nan(),
            V::Str(s) => !s.is_empty(),
            _ => true,
        }
    }

    fn same(&self, a: &V, b: &V) -> bool {
        match (a, b) {
            (V::Undefined, V::Undefined) | (V::Null, V::Null) => true,
            (V::Bool(a), V::Bool(b)) => a == b,
            (V::Num(a), V::Num(b)) => a == b,
            (V::Str(a), V::Str(b)) => a == b,
            (V::Array(a), V::Array(b)) | (V::Object(a), V::Object(b)) | (V::Func(a), V::Func(b)) | (V::Set(a), V::Set(b)) => a == b,
            (V::Native(a), V::Native(b)) => a == b,
            _ => false,
        }
    }

    /// `String(v)`
    fn show(&mut self, v: &V) -> Result<String> {
        let out = match v {
            V::Undefined => "undefined".into(),
            V::Null => "null".into(),
            V::Bool(b) => b.to_string(),
            V::Num(n) => number_text(*n),
            V::Str(s) | V::Url(s) => s.to_string(),
            V::Regex(s, f) => format!("/{s}/{f}"),
            V::Array(i) => self.join(*i, ",")?,
            _ => return self.fail("an object is used as a text"),
        };
        self.work(out.len() / 16)?;
        Ok(out)
    }

    fn join(&mut self, i: usize, by: &str) -> Result<String> {
        let items = self.arrays[i].clone();
        self.deeper(|m| {
            let mut out = String::new();
            for (n, v) in items.iter().enumerate() {
                if n > 0 {
                    out += by;
                }
                if !matches!(v, V::Undefined | V::Null) {
                    out += &m.show(v)?;
                }
                m.work(by.len() / 16)?;
            }
            Ok(out)
        })
    }

    fn deeper<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.depth >= MAX_DEPTH {
            return self.fail("it is nested too deeply");
        }
        self.depth += 1;
        let out = f(self);
        self.depth -= 1;
        out
    }

    /// Items of anything that `...` and `for` accept.
    fn items(&mut self, v: &V) -> Result<Vec<V>> {
        let out = match v {
            V::Array(i) | V::Set(i) => self.arrays[*i].clone(),
            V::Str(s) => s.chars().map(|c| text(c.encode_utf8(&mut [0; 4]))).collect(),
            _ => return self.fail("a value is not a list"),
        };
        self.work(out.len())?;
        Ok(out)
    }

    /// Own properties, for `{ ...v }` and `Object.keys`.
    fn pairs(&mut self, v: &V) -> Result<Vec<(Name, V)>> {
        let out = match v {
            V::Object(i) => self.objects[*i].clone(),
            V::Array(i) => self.arrays[*i].iter().enumerate().map(|(n, v)| (n.to_string().into(), v.clone())).collect(),
            V::Undefined | V::Null | V::Bool(_) | V::Num(_) | V::Set(_) => vec![],
            _ => return self.fail("the properties of a value are not known"),
        };
        self.work(out.len())?;
        Ok(out)
    }

    fn set(&mut self, object: usize, key: &str, value: V) {
        let list = &mut self.objects[object];
        match list.iter_mut().find(|p| &*p.0 == key) {
            Some(p) => p.1 = value,
            None => list.push((key.into(), value)),
        }
    }

    fn extend(&mut self, object: usize, more: Vec<(Name, V)>) -> Result<()> {
        // Finding the same names again takes time for large objects.
        self.work(more.len().saturating_mul(self.objects[object].len()) / 32)?;
        more.into_iter().for_each(|(k, v)| self.set(object, &k, v));
        Ok(())
    }

    fn get(&mut self, of: &V, key: &V) -> Result<V> {
        let name = match key {
            V::Num(n) => number_text(*n),
            k => self.show(k)?,
        };
        let known = |list: &[&str]| list.contains(&&*name);
        let method = |v: &V| Ok(V::Method(v.clone().into(), name.as_str().into()));
        let chars = |s: &str| s.encode_utf16().count() as f64;
        match of {
            V::Object(i) => Ok(self.objects[*i].iter().find(|p| *p.0 == *name).map_or(V::Undefined, |p| p.1.clone())),
            V::Array(i) if name == "length" => Ok(V::Num(self.arrays[*i].len() as f64)),
            V::Array(i) if name.parse::<usize>().is_ok() => Ok(self.arrays[*i].get(name.parse::<usize>()?).cloned().unwrap_or(V::Undefined)),
            V::Array(_) if known(&LIST) => method(of),
            V::Set(i) if name == "size" => Ok(V::Num(self.arrays[*i].len() as f64)),
            V::Set(_) if known(&["has", "add", "values", "keys", "forEach"]) => method(of),
            V::Str(s) if name == "length" => Ok(V::Num(chars(s))),
            V::Str(s) if name.parse::<usize>().is_ok() => Ok(s.chars().nth(name.parse()?).map_or(V::Undefined, |c| text(&c.to_string()))),
            V::Str(_) if known(&TEXT) => method(of),
            V::Regex(s, _) if name == "source" => Ok(V::Str(s.clone())),
            V::Regex(_, f) if name == "flags" => Ok(V::Str(f.clone())),
            V::Regex(..) if known(&["test", "toString"]) => method(of),
            V::Url(s) if name == "href" => Ok(V::Str(s.clone())),
            V::Url(s) if name == "pathname" => Ok(text(s.strip_prefix("file://").unwrap_or(s))),
            V::Url(_) if name == "toString" => method(of),
            V::Num(_) | V::Bool(_) if name == "toString" => method(of),
            V::Native(n) => self.native(&n.clone(), &name),
            V::Undefined | V::Null => self.fail(format!("\"{name}\" of an empty value")),
            _ => self.fail(format!("\"{name}\"")),
        }
    }

    /// Property of a known function or module.
    fn native(&mut self, of: &str, key: &str) -> Result<V> {
        let plain = of.strip_prefix("node:").unwrap_or(of);
        let here = self.file.clone();
        let known = match plain {
            "path" | "path/posix" if key == "default" => return Ok(V::Native(plain.into())),
            "path" | "path/posix" if key == "posix" => return Ok(V::Native("path/posix".into())),
            "path" if key == "sep" => return Ok(text(std::path::MAIN_SEPARATOR_STR)),
            "path/posix" if key == "sep" => return Ok(text("/")),
            "path" | "path/posix" => PATH.contains(&key),
            "fs" if key == "promises" || key == "default" => return Ok(V::Native("fs".into())),
            "fs/promises" if key == "default" => return Ok(V::Native("fs".into())),
            "fs" | "fs/promises" => ["readFileSync", "existsSync", "readFile"].contains(&key),
            "url" if key == "default" => return Ok(V::Native("url".into())),
            "url" => ["fileURLToPath", "pathToFileURL", "URL"].contains(&key),
            "module" => key == "createRequire",
            "process" if key == "default" => return Ok(V::Native("process".into())),
            "process" if key == "env" => return Ok(V::Native("process.env".into())),
            "process" if key == "platform" => return Ok(text(if cfg!(windows) { "win32" } else if cfg!(target_os = "macos") { "darwin" } else { "linux" })),
            "process" => key == "cwd",
            "process.env" => return Ok(std::env::var(key).map_or(V::Undefined, |v| text(&v))),
            "import.meta" if key == "url" => return Ok(text(&url(&here))),
            "import.meta" if key == "filename" => return Ok(text(&here.show())),
            "import.meta" if key == "dirname" => return Ok(text(&self.dir().show())),
            "import.meta" => key == "resolve",
            "require" => key == "resolve",
            "Object" => OBJECT.contains(&key),
            "Array" => ["isArray", "from", "of"].contains(&key),
            "JSON" => ["parse", "stringify"].contains(&key),
            "String" => key == "raw",
            "console" => true,
            // These packages only bring helpers and types for configurations.
            "cspell" | "cspell-lib" | "@cspell/cspell-types" if key == "defineConfig" => return Ok(V::Native("defineConfig".into())),
            "cspell" | "cspell-lib" | "@cspell/cspell-types" if key == "default" => return Ok(V::Native(of.into())),
            _ => false,
        };
        if known { Ok(V::Native(format!("{plain}.{key}").into())) } else { self.fail(format!("\"{key}\" of \"{of}\"")) }
    }

    fn dir(&self) -> PathBuf {
        self.file.parent().unwrap_or(Path::new("/")).to_owned()
    }

    fn path(&mut self, v: Option<&V>) -> Result<PathBuf> {
        match v {
            Some(V::Url(u)) => match from_url(u) {
                Some(p) => Ok(normalize(Path::new(&p))),
                None => self.fail("an address of the internet"),
            },
            // The folder that Node.js would run in is the current one.
            Some(V::Str(s)) => Ok(normalize(&std::env::current_dir()?.join(&**s))),
            _ => self.fail("a path is missing"),
        }
    }

    fn read(&mut self, path: &Path) -> Result<String> {
        let out = read_plain(path).map_err(|e| anyhow!("Cannot read \"{}\": {e}", path.show()))?;
        self.work(out.len() / 16)?;
        self.files.push(path.to_owned());
        Ok(out)
    }

    /// Value of a module: a known one, or a file.
    fn import(&mut self, name: &str) -> Result<V> {
        let plain = name.strip_prefix("node:").unwrap_or(name);
        if ["path", "path/posix", "fs", "fs/promises", "url", "module", "process", "cspell", "cspell-lib", "@cspell/cspell-types"].contains(&plain) {
            return Ok(V::Native(plain.into()));
        }
        let path = self.locate(name)?;
        self.module(&path)
    }

    fn locate(&self, name: &str) -> Result<PathBuf> {
        let from = self.file.clone();
        if let Some(p) = from_url(name) {
            return Ok(normalize(Path::new(&p)));
        }
        if !name.starts_with('.') && !paths::is_absolute(name) {
            return (self.resolve)(name, &from).ok_or_else(|| anyhow!("Cannot find package \"{name}\""));
        }
        let path = normalize(&self.dir().join(name));
        let mut options = vec![path.clone()];
        let add = |e: &str| PathBuf::from(format!("{}{e}", path.text()));
        options.extend([".js", ".json", ".cjs", ".mjs", ".ts", "/index.js", "/index.ts"].map(add));
        // TypeScript files are imported with the name of the result.
        options.extend([("js", "ts"), ("mjs", "mts"), ("cjs", "cts")].iter().filter(|(e, _)| path.extension().is_some_and(|x| x == *e)).map(|(_, t)| path.with_extension(t)));
        options.into_iter().find(|p| crate::pnp::is_file(p)).ok_or_else(|| anyhow!("Cannot find \"{name}\""))
    }

    fn module(&mut self, path: &Path) -> Result<V> {
        match self.modules.get(path) {
            Some(Some(v)) => return Ok(v.clone()),
            Some(None) => return self.fail("files import each other"),
            None => {}
        }
        self.modules.insert(path.to_owned(), None);
        let source = self.read(path)?;
        let before = (std::mem::replace(&mut self.file, path.to_owned()), self.at);
        let value = self.deeper(|m| m.file_value(path, &source));
        let value = match value {
            Ok(v) => v,
            // The first message has the place where it happened.
            Err(e) if e.is::<Located>() => return Err(e),
            Err(e) => {
                let head = &source[..self.at.min(source.len())];
                let row = head.matches('\n').count() + 1;
                let col = head[head.rfind('\n').map_or(0, |i| i + 1)..].chars().count() + 1;
                return Err(Located(format!("{}:{row}:{col} {e}", path.show())).into());
            }
        };
        (self.file, self.at) = before;
        self.modules.insert(path.to_owned(), Some(value.clone()));
        Ok(value)
    }

    /// `module.exports`, or an object of everything that is exported.
    fn file_value(&mut self, path: &Path, source: &str) -> Result<V> {
        let ext = path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
        if !["js", "mjs", "cjs", "ts", "mts", "cts"].contains(&&*ext) {
            let value = crate::config::parse_any(path, source)?;
            let value = self.value_of(&value)?;
            let all = self.object(vec![("default".into(), value.clone())])?;
            return Ok(if ext == "json" { value } else { all });
        }
        let (code, modern) = match js_parse::parse(source, ext.ends_with("ts")) {
            Ok(c) => c,
            Err(e) => {
                self.at = e.at;
                bail!("{}", e.text);
            }
        };
        let scope = self.scope(None);
        let exports = self.object(vec![])?;
        let V::Object(out) = exports else { unreachable!() };
        let module = self.object(vec![("exports".into(), exports.clone())])?;
        let top = &mut self.scopes[scope].names;
        if modern {
            top.insert("*".into(), exports.clone());
        } else {
            top.insert("module".into(), module.clone());
            top.insert("exports".into(), exports.clone());
        }
        top.insert("require".into(), V::Native("require".into()));
        top.insert("__filename".into(), text(&path.text()));
        top.insert("__dirname".into(), text(&path.parent().unwrap_or(path).text()));
        // Exports are filled at the end, when all names have their values.
        let late: Vec<&Stmt> = code.iter().filter(|s| matches!(s, Stmt::Export(..))).collect();
        self.hoist(&code, scope);
        for s in &code {
            if !matches!(s, Stmt::Export(..))
                && let Flow::Return(_) = self.statement(s, scope)?
            {
                return self.fail("\"return\" outside of a function");
            }
        }
        for s in late {
            let Stmt::Export(names, from, at) = s else { continue };
            self.at = *at;
            let source = match from {
                Some(f) => Some(self.import(f)?),
                None => None,
            };
            for (a, b) in names {
                let value = match &source {
                    Some(m) => self.exported(m, a)?,
                    None => match self.find(scope, a) {
                        Some(s) => self.scopes[s].names[a].clone(),
                        None => return self.fail(format!("\"{a}\" is not known")),
                    },
                };
                self.set(out, b, value);
            }
        }
        if modern { Ok(exports) } else { self.get(&module, &text("exports")) }
    }

    /// Something that a module exports.
    fn exported(&mut self, module: &V, name: &str) -> Result<V> {
        if name == "*" {
            return Ok(module.clone());
        }
        let value = match module {
            V::Object(i) => self.objects[*i].iter().find(|p| &*p.0 == name).map(|p| p.1.clone()),
            V::Native(n) => Some(self.native(&n.clone(), name)?),
            _ => None,
        };
        match value {
            Some(v) => Ok(v),
            // CommonJS and JSON
            None if name == "default" => Ok(module.clone()),
            None => self.fail(format!("\"{name}\" is not exported")),
        }
    }

    fn hoist(&mut self, code: &[Stmt], scope: usize) {
        for s in code {
            if let Stmt::Func(name, f) = s {
                self.funcs.push((f.clone(), scope));
                let f = V::Func(self.funcs.len() - 1);
                self.scopes[scope].names.insert(name.clone(), f);
            }
        }
    }

    fn block(&mut self, code: &[Stmt], parent: usize) -> Result<Flow> {
        let scope = self.scope(Some(parent));
        self.hoist(code, scope);
        self.deeper(|m| {
            for s in code {
                if let Flow::Return(v) = m.statement(s, scope)? {
                    return Ok(Flow::Return(v));
                }
            }
            Ok(Flow::Next)
        })
    }

    fn statement(&mut self, s: &Stmt, scope: usize) -> Result<Flow> {
        self.work(0)?;
        match s {
            Stmt::Let(p, e) => {
                let v = self.eval(e, scope)?;
                self.bind(p, v, scope)?;
            }
            Stmt::Expr(e) => drop(self.eval(e, scope)?),
            Stmt::Return(e) => return Ok(Flow::Return(self.eval(e, scope)?)),
            Stmt::If(test, yes, no) => {
                let v = self.eval(test, scope)?;
                return self.block(if self.truth(&v) { yes } else { no }, scope);
            }
            Stmt::For(target, list, body, keys) => {
                let list = self.eval(list, scope)?;
                let items = if *keys { self.pairs(&list)?.into_iter().map(|p| V::Str(p.0)).collect() } else { self.items(&list)? };
                for v in items {
                    let inner = self.scope(Some(scope));
                    self.bind(target, v, inner)?;
                    if let Flow::Return(v) = self.block(body, inner)? {
                        return Ok(Flow::Return(v));
                    }
                }
            }
            Stmt::Block(code) => return self.block(code, scope),
            Stmt::Throw(at) => {
                self.at = *at;
                return self.fail("\"throw\"");
            }
            Stmt::Import(names, from, at) => {
                self.at = *at;
                let module = self.import(from)?;
                for (a, b) in names {
                    self.at = *at;
                    let v = self.exported(&module, a)?;
                    self.scopes[scope].names.insert(b.clone(), v);
                }
            }
            Stmt::ExportDefault(e) => {
                let v = self.eval(e, scope)?;
                self.export("default", v, scope);
            }
            Stmt::ExportAll(from, at) => {
                self.at = *at;
                let module = self.import(from)?;
                for (k, v) in self.pairs(&module)? {
                    if &*k != "default" {
                        self.export(&k, v, scope);
                    }
                }
            }
            Stmt::Func(..) | Stmt::Export(..) => {}
        }
        Ok(Flow::Next)
    }

    fn export(&mut self, name: &str, value: V, scope: usize) {
        if let Some(V::Object(out)) = self.scopes[scope].names.get("*").cloned() {
            self.set(out, name, value);
        }
    }

    fn bind(&mut self, p: &Pattern, v: V, scope: usize) -> Result<()> {
        match p {
            Pattern::Name(n) => drop(self.scopes[scope].names.insert(n.clone(), v)),
            Pattern::Default(p, e) => {
                let v = if matches!(v, V::Undefined) { self.eval(e, scope)? } else { v };
                self.bind(p, v, scope)?;
            }
            Pattern::Rest(p) => self.bind(p, v, scope)?,
            Pattern::Array(list) => {
                let items = self.items(&v)?;
                for (i, p) in list.iter().enumerate() {
                    match p {
                        Some(Pattern::Rest(p)) => {
                            let rest = self.list(items.get(i..).unwrap_or_default().to_vec())?;
                            self.bind(p, rest, scope)?;
                        }
                        Some(p) => self.bind(p, items.get(i).cloned().unwrap_or(V::Undefined), scope)?,
                        None => {}
                    }
                }
            }
            Pattern::Object(list, rest) => {
                let mut taken = vec![];
                for (key, p) in list {
                    let key = self.eval(key, scope)?;
                    let value = if let (V::Native(_), V::Str(k)) = (&v, &key) { self.exported(&v, k)? } else { self.get(&v, &key)? };
                    taken.push(self.show(&key)?);
                    self.bind(p, value, scope)?;
                }
                if let Some(name) = rest {
                    let left = self.pairs(&v)?.into_iter().filter(|p| !taken.iter().any(|t| **t == *p.0)).collect();
                    let left = self.object(left)?;
                    self.scopes[scope].names.insert(name.clone(), left);
                }
            }
        }
        Ok(())
    }

    fn eval(&mut self, e: &Expr, scope: usize) -> Result<V> {
        self.work(0)?;
        self.deeper(|m| m.value(e, scope))
    }

    fn args(&mut self, items: &[Item], scope: usize) -> Result<Vec<V>> {
        let mut out = vec![];
        for i in items {
            match i {
                Item::One(e) => out.push(self.eval(e, scope)?),
                Item::Spread(e) => {
                    let v = self.eval(e, scope)?;
                    out.extend(self.items(&v)?);
                }
            }
        }
        Ok(out)
    }

    fn value(&mut self, e: &Expr, scope: usize) -> Result<V> {
        Ok(match e {
            Expr::Undefined => V::Undefined,
            Expr::Null => V::Null,
            Expr::Bool(b) => V::Bool(*b),
            Expr::Num(n) => V::Num(*n),
            Expr::Str(s) => V::Str(s.clone()),
            Expr::Regex(s, f) => V::Regex(s.clone(), f.clone()),
            Expr::Meta => V::Native("import.meta".into()),
            Expr::Template(texts, values) => {
                let mut out = String::new();
                for (i, t) in texts.iter().enumerate() {
                    out += &t.0;
                    if let Some(v) = values.get(i) {
                        let v = self.eval(v, scope)?;
                        out += &self.show(&v)?;
                    }
                }
                self.string(out)?
            }
            Expr::Tagged(tag, template, at) => {
                let tag = self.eval(tag, scope)?;
                self.at = *at;
                let (V::Native(n), Expr::Template(texts, values)) = (tag, &**template) else { return self.fail("this kind of template") };
                if &*n != "String.raw" {
                    return self.fail("this kind of template");
                }
                let mut out = String::new();
                for (i, t) in texts.iter().enumerate() {
                    out += &t.1;
                    if let Some(v) = values.get(i) {
                        let v = self.eval(v, scope)?;
                        out += &self.show(&v)?;
                    }
                }
                self.string(out)?
            }
            Expr::Name(n, at) => match self.find(scope, n) {
                Some(s) => self.scopes[s].names[n].clone(),
                None if ["Object", "Array", "JSON", "String", "Boolean", "Number", "process", "console", "Set", "RegExp", "URL", "Promise"].contains(&&**n) => V::Native(n.clone()),
                None => {
                    self.at = *at;
                    return self.fail(format!("\"{n}\" is not known"));
                }
            },
            Expr::Array(items) => {
                let items = self.args(items, scope)?;
                self.list(items)?
            }
            Expr::Object(props) => {
                let out = self.object(vec![])?;
                let V::Object(id) = out else { unreachable!() };
                for p in props {
                    match p {
                        Prop::Pair(k, v) => {
                            let k = self.eval(k, scope)?;
                            let k = self.show(&k)?;
                            let v = self.eval(v, scope)?;
                            self.extend(id, vec![(k.into(), v)])?;
                        }
                        Prop::Spread(v) => {
                            let v = self.eval(v, scope)?;
                            let more = self.pairs(&v)?;
                            self.extend(id, more)?;
                        }
                    }
                }
                out
            }
            Expr::Chain(e) => self.chain(e, scope)?.unwrap_or(V::Undefined),
            Expr::Member(..) | Expr::Call(..) => self.chain(e, scope)?.unwrap_or(V::Undefined),
            Expr::New(target, args, at) => {
                let target = self.eval(target, scope)?;
                let args = self.args(args, scope)?;
                self.at = *at;
                self.create(&target, &args)?
            }
            Expr::Func(f) => {
                self.funcs.push((f.clone(), scope));
                V::Func(self.funcs.len() - 1)
            }
            Expr::Unary(op, e) => {
                if let ("typeof", Expr::Name(n, _)) = (*op, &**e)
                    && self.find(scope, n).is_none()
                {
                    return Ok(text("undefined"));
                }
                let v = self.eval(e, scope)?;
                match (*op, &v) {
                    ("!", v) => V::Bool(!self.truth(v)),
                    ("-", V::Num(n)) => V::Num(-n),
                    ("+", V::Num(n)) => V::Num(*n),
                    ("+", V::Str(s)) => V::Num(s.trim().parse().unwrap_or(f64::NAN)),
                    ("void", _) => V::Undefined,
                    ("typeof", v) => text(match v {
                        V::Undefined => "undefined",
                        V::Bool(_) => "boolean",
                        V::Num(_) => "number",
                        V::Str(_) => "string",
                        V::Func(_) | V::Method(..) => "function",
                        V::Native(_) => return self.fail("this kind of \"typeof\""),
                        _ => "object",
                    }),
                    _ => return self.fail(format!("\"{op}\" with this value")),
                }
            }
            Expr::Binary(op, a, b, at) => {
                let a = self.eval(a, scope)?;
                match *op {
                    "&&" if !self.truth(&a) => return Ok(a),
                    "||" if self.truth(&a) => return Ok(a),
                    "??" if !matches!(a, V::Undefined | V::Null) => return Ok(a),
                    "&&" | "||" | "??" => return self.eval(b, scope),
                    _ => {}
                }
                let b = self.eval(b, scope)?;
                self.at = *at;
                self.binary(op, &a, &b)?
            }
            Expr::Cond(test, yes, no) => {
                let v = self.eval(test, scope)?;
                self.eval(if self.truth(&v) { yes } else { no }, scope)?
            }
            Expr::Assign(target, op, value, at) => {
                let old = if op.is_empty() { V::Undefined } else { self.eval(target, scope)? };
                match *op {
                    "&&" if !self.truth(&old) => return Ok(old),
                    "||" if self.truth(&old) => return Ok(old),
                    "??" if !matches!(old, V::Undefined | V::Null) => return Ok(old),
                    _ => {}
                }
                let mut v = self.eval(value, scope)?;
                self.at = *at;
                if !["", "&&", "||", "??"].contains(op) {
                    v = self.binary(op, &old, &v)?;
                }
                self.assign(target, v.clone(), scope)?;
                v
            }
        })
    }

    fn assign(&mut self, target: &Expr, v: V, scope: usize) -> Result<()> {
        match target {
            Expr::Name(n, _) => match self.find(scope, n) {
                Some(s) => drop(self.scopes[s].names.insert(n.clone(), v)),
                None => return self.fail(format!("\"{n}\" is not known")),
            },
            Expr::Member(of, key, _, at) => {
                let of = self.eval(of, scope)?;
                let key = self.eval(key, scope)?;
                self.at = *at;
                match (&of, &key) {
                    (V::Object(i), k) => {
                        let k = self.show(k)?;
                        self.extend(*i, vec![(k.into(), v)])?;
                    }
                    (V::Array(i), V::Num(n)) if *n >= 0.0 && *n <= self.arrays[*i].len() as f64 => {
                        let n = *n as usize;
                        if n == self.arrays[*i].len() { self.arrays[*i].push(v) } else { self.arrays[*i][n] = v }
                    }
                    _ => return self.fail("this kind of assignment"),
                }
            }
            _ => return self.fail("this kind of assignment"),
        }
        Ok(())
    }

    fn binary(&mut self, op: &str, a: &V, b: &V) -> Result<V> {
        Ok(match (op, a, b) {
            ("===", ..) => V::Bool(self.same(a, b)),
            ("!==", ..) => V::Bool(!self.same(a, b)),
            ("==" | "!=", ..) => {
                let empty = |v: &V| matches!(v, V::Undefined | V::Null);
                if std::mem::discriminant(a) != std::mem::discriminant(b) && !empty(a) && !empty(b) {
                    return self.fail(format!("\"{op}\" with these values"));
                }
                V::Bool((self.same(a, b) || empty(a) && empty(b)) == (op == "=="))
            }
            ("+", V::Num(a), V::Num(b)) => V::Num(a + b),
            ("+", V::Str(_), _) | ("+", _, V::Str(_)) => {
                let out = self.show(a)? + &self.show(b)?;
                self.string(out)?
            }
            ("-", V::Num(a), V::Num(b)) => V::Num(a - b),
            ("*", V::Num(a), V::Num(b)) => V::Num(a * b),
            ("/", V::Num(a), V::Num(b)) => V::Num(a / b),
            ("%", V::Num(a), V::Num(b)) => V::Num(a % b),
            ("**", V::Num(a), V::Num(b)) => V::Num(a.powf(*b)),
            ("<", V::Num(a), V::Num(b)) => V::Bool(a < b),
            (">", V::Num(a), V::Num(b)) => V::Bool(a > b),
            ("<=", V::Num(a), V::Num(b)) => V::Bool(a <= b),
            (">=", V::Num(a), V::Num(b)) => V::Bool(a >= b),
            ("<", V::Str(a), V::Str(b)) => V::Bool(a < b),
            (">", V::Str(a), V::Str(b)) => V::Bool(a > b),
            _ => return self.fail(format!("\"{op}\" with these values")),
        })
    }

    /// Members and calls; `None` if `?.` found nothing.
    fn chain(&mut self, e: &Expr, scope: usize) -> Result<Option<V>> {
        self.work(0)?;
        self.deeper(|m| match e {
            Expr::Member(of, key, optional, at) => {
                let Some(of) = m.chain(of, scope)? else { return Ok(None) };
                if *optional && matches!(of, V::Undefined | V::Null) {
                    return Ok(None);
                }
                let key = m.eval(key, scope)?;
                m.at = *at;
                m.get(&of, &key).map(Some)
            }
            Expr::Call(f, args, optional, at) => {
                if let Expr::Name(n, _) = &**f
                    && &**n == "import"
                {
                    let args = m.args(args, scope)?;
                    m.at = *at;
                    let name = args.first().cloned().unwrap_or(V::Undefined);
                    let name = m.show(&name)?;
                    let module = m.import(&name)?;
                    let default = m.exported(&module, "default")?;
                    if let V::Object(i) = &module
                        && m.objects[*i].iter().any(|p| &*p.0 == "default")
                    {
                        return Ok(Some(module));
                    }
                    let mut all = m.pairs(&default).unwrap_or_default();
                    all.push(("default".into(), default));
                    return m.object(all).map(Some);
                }
                let Some(f) = m.chain(f, scope)? else { return Ok(None) };
                if *optional && matches!(f, V::Undefined | V::Null) {
                    return Ok(None);
                }
                let args = m.args(args, scope)?;
                m.at = *at;
                m.call(&f, args).map(Some)
            }
            Expr::Name(..) | Expr::Array(_) | Expr::Object(_) => m.eval(e, scope).map(Some),
            _ => m.eval(e, scope).map(Some),
        })
    }

    fn call(&mut self, f: &V, args: Vec<V>) -> Result<V> {
        self.work(args.len())?;
        match f {
            V::Func(i) => {
                let (func, parent) = self.funcs[*i].clone();
                let scope = self.scope(Some(parent));
                let mut args = args.into_iter();
                for p in &func.params {
                    let v = if let Pattern::Rest(_) = p { self.list(args.by_ref().collect())? } else { args.next().unwrap_or(V::Undefined) };
                    self.bind(p, v, scope)?;
                }
                Ok(match self.block(&func.body, scope)? {
                    Flow::Return(v) => v,
                    Flow::Next => V::Undefined,
                })
            }
            V::Native(n) => self.call_native(&n.clone(), &args),
            V::Method(of, name) => match &**of {
                V::Array(i) => self.list_method(*i, name, &args),
                V::Set(i) => self.set_method(*i, name, &args),
                V::Str(s) => self.text_method(&s.clone(), name, &args),
                V::Regex(s, f) if &**name == "test" => {
                    let value = args.first().cloned().unwrap_or(V::Undefined);
                    let value = self.show(&value)?;
                    Ok(V::Bool(!self.matches(s, f, &value)?.is_empty()))
                }
                v => {
                    let out = self.show(v)?;
                    self.string(out)
                }
            },
            _ => self.fail("a value that is not a function is called"),
        }
    }

    /// Places of a regular expression in a text.
    fn matches(&mut self, source: &str, flags: &str, value: &str) -> Result<Vec<(usize, usize)>> {
        self.work(1000 + value.len() / 16)?;
        let mut out = vec![];
        match JsRegex::new(source, flags) {
            Some(r) => r.find_all(value, &mut out),
            None => return self.fail("this regular expression"),
        }
        self.work(out.len())?;
        Ok(out)
    }

    fn create(&mut self, target: &V, args: &[V]) -> Result<V> {
        let V::Native(n) = target else { return self.fail("\"new\" with this value") };
        match (&**n, args) {
            ("Set", _) => {
                let items = match args.first() {
                    None | Some(V::Undefined | V::Null) => vec![],
                    Some(v) => self.items(v)?,
                };
                let mut seen = rustc_hash::FxHashSet::default();
                let mut out: Vec<V> = vec![];
                for v in items {
                    let new = match &v {
                        V::Str(s) => seen.insert(s.clone()),
                        v => {
                            self.work(out.len())?;
                            !out.iter().any(|o| self.same(o, v))
                        }
                    };
                    if new {
                        out.push(v);
                    }
                }
                self.arrays.push(out);
                Ok(V::Set(self.arrays.len() - 1))
            }
            ("URL" | "url.URL", [first, rest @ ..]) => {
                let first = self.show(first)?;
                if first.contains("://") {
                    return Ok(V::Url(first.into()));
                }
                let base = rest.first().cloned().unwrap_or(V::Undefined);
                let base = self.show(&base)?;
                let Some(folder) = from_url(&base[..base.rfind('/').map_or(0, |i| i + 1)]) else { return self.fail("this address") };
                let mut path = normalize(&Path::new(&folder).join(crate::glob::percent_decode(&first).unwrap_or(first.clone()))).text().into_owned();
                if first.ends_with('/') || first == "." || first == ".." {
                    path.push('/');
                }
                Ok(V::Url(url(Path::new(&path)).into()))
            }
            ("RegExp", _) => self.call_native("RegExp", args),
            _ => self.fail(format!("\"new {n}\"")),
        }
    }

    fn call_native(&mut self, name: &str, args: &[V]) -> Result<V> {
        let first = args.first().cloned().unwrap_or(V::Undefined);
        Ok(match name {
            "defineConfig" => first,
            n if n.starts_with("console.") => V::Undefined,
            "require" => {
                let name = self.show(&first)?;
                self.import(&name)?
            }
            "module.createRequire" => V::Native("require".into()),
            "require.resolve" | "import.meta.resolve" => {
                let wanted = self.show(&first)?;
                let path = self.locate(&wanted)?;
                if name.starts_with('r') { text(&path.show()) } else { text(&url(&path)) }
            }
            "process.cwd" => text(&std::env::current_dir()?.show()),
            "path.join" | "path.resolve" | "path.normalize" | "path/posix.join" | "path/posix.resolve" | "path/posix.normalize" => {
                let mut path = if name.ends_with("resolve") { std::env::current_dir()? } else { PathBuf::new() };
                for (i, a) in args.iter().enumerate() {
                    let V::Str(a) = a else { return self.fail("a path is missing") };
                    // `join` puts an absolute path below the one before it.
                    path.push(if name.ends_with("join") && i > 0 { a.trim_start_matches(['/', std::path::MAIN_SEPARATOR]) } else { a });
                }
                self.work(path.as_os_str().len())?;
                if name.starts_with("path/posix") { text(&normalize(&path).text()) } else { text(&normalize(&path).show()) }
            }
            "path.dirname" | "path.basename" | "path.extname" | "path/posix.dirname" | "path/posix.basename" | "path/posix.extname" => {
                let p = self.show(&first)?;
                let p = Path::new(&p);
                let last = p.file_name().unwrap_or_default().to_string_lossy();
                match &name[name.rfind('.').unwrap_or(0) + 1..] {
                    "dirname" => text(&p.parent().map_or(".".into(), |d| if d.as_os_str().is_empty() { ".".into() } else { d.text() })),
                    "basename" => {
                        let end = args.get(1).cloned().unwrap_or(text(""));
                        let end = self.show(&end)?;
                        text(last.strip_suffix(&*end).unwrap_or(&last))
                    }
                    _ => text(&p.extension().map_or(String::new(), |e| format!(".{}", e.to_string_lossy()))),
                }
            }
            "url.fileURLToPath" => {
                let at = self.show(&first)?;
                match from_url(&at) {
                    Some(p) => text(&p),
                    None => return self.fail("this address"),
                }
            }
            "url.pathToFileURL" => V::Url(url(&self.path(Some(&first))?).into()),
            "fs.readFileSync" | "fs.readFile" | "fs/promises.readFile" => {
                let path = self.path(Some(&first))?;
                let out = self.read(&path)?;
                self.string(out)?
            }
            "fs.existsSync" => {
                let path = self.path(Some(&first))?;
                V::Bool(path.exists())
            }
            "Object.keys" => {
                let list = self.pairs(&first)?.into_iter().map(|p| V::Str(p.0)).collect();
                self.list(list)?
            }
            "Object.values" => {
                let list = self.pairs(&first)?.into_iter().map(|p| p.1).collect();
                self.list(list)?
            }
            "Object.entries" => {
                let mut out = vec![];
                for (k, v) in self.pairs(&first)? {
                    out.push(self.list(vec![V::Str(k), v])?);
                }
                self.list(out)?
            }
            "Object.assign" => {
                let V::Object(id) = first else { return self.fail("\"Object.assign\" with this value") };
                for a in &args[1..] {
                    let more = self.pairs(a)?;
                    self.extend(id, more)?;
                }
                first
            }
            "Object.fromEntries" => {
                let out = self.object(vec![])?;
                let V::Object(id) = out else { unreachable!() };
                for e in self.items(&first)? {
                    let pair = self.items(&e)?;
                    let [k, v, ..] = &pair[..] else { return self.fail("\"Object.fromEntries\" with this value") };
                    let k = self.show(k)?;
                    self.extend(id, vec![(k.into(), v.clone())])?;
                }
                out
            }
            "Object.freeze" => first,
            "Array.isArray" => V::Bool(matches!(first, V::Array(_))),
            "Array.of" => self.list(args.to_vec())?,
            "Array.from" => {
                let items = self.items(&first)?;
                let list = self.list(items)?;
                match (args.get(1), &list) {
                    (Some(f), V::Array(i)) => self.list_method(*i, "map", std::slice::from_ref(f))?,
                    _ => list,
                }
            }
            "JSON.parse" => {
                let value: Value = serde_json::from_str(&self.show(&first)?)?;
                self.value_of(&value)?
            }
            "JSON.stringify" => match (&args[args.len().min(1)..], self.json(&first, 0)?) {
                (_, None) => V::Undefined,
                ([], Some(v)) => self.string(v.to_string())?,
                ([V::Null | V::Undefined, ..], Some(v)) => self.string(serde_json::to_string_pretty(&v)?)?,
                _ => return self.fail("this kind of \"JSON.stringify\""),
            },
            "String" => {
                let out = if args.is_empty() { String::new() } else { self.show(&first)? };
                self.string(out)?
            }
            "Boolean" => V::Bool(self.truth(&first)),
            "Number" => match &first {
                V::Num(n) => V::Num(*n),
                V::Str(s) if s.trim().is_empty() => V::Num(0.0),
                V::Str(s) => V::Num(s.trim().parse().unwrap_or(f64::NAN)),
                _ => return self.fail("\"Number\" with this value"),
            },
            "RegExp" => {
                let (source, old) = match &first {
                    V::Regex(s, f) => (s.clone(), f.clone()),
                    v => (self.show(v)?.into(), "".into()),
                };
                match args.get(1) {
                    Some(V::Str(f)) => V::Regex(source, f.clone()),
                    _ => V::Regex(source, old),
                }
            }
            _ => return self.fail(format!("\"{name}\"")),
        })
    }

    fn set_method(&mut self, i: usize, name: &str, args: &[V]) -> Result<V> {
        let first = args.first().cloned().unwrap_or(V::Undefined);
        self.work(self.arrays[i].len() / 8)?;
        let has = self.arrays[i].iter().any(|v| self.same(v, &first));
        Ok(match name {
            "has" => V::Bool(has),
            "add" => {
                if !has {
                    self.arrays[i].push(first);
                }
                V::Set(i)
            }
            "forEach" => self.list_method(i, name, args)?,
            _ => {
                let items = self.arrays[i].clone();
                self.list(items)?
            }
        })
    }

    fn list_method(&mut self, i: usize, name: &str, args: &[V]) -> Result<V> {
        let first = args.first().cloned().unwrap_or(V::Undefined);
        let items = self.arrays[i].clone();
        self.work(items.len())?;
        Ok(match name {
            "map" | "filter" | "flatMap" | "find" | "some" | "every" | "forEach" => {
                let mut out = vec![];
                for (n, v) in items.into_iter().enumerate() {
                    let plain = matches!(first, V::Native(_));
                    let r = self.call(&first, if plain { vec![v.clone()] } else { vec![v.clone(), V::Num(n as f64), V::Array(i)] })?;
                    let yes = self.truth(&r);
                    match name {
                        "map" => out.push(r),
                        "flatMap" => match r {
                            V::Array(_) => out.extend(self.items(&r)?),
                            r => out.push(r),
                        },
                        "filter" if yes => out.push(v),
                        "find" if yes => return Ok(v),
                        "some" if yes => return Ok(V::Bool(true)),
                        "every" if !yes => return Ok(V::Bool(false)),
                        _ => {}
                    }
                }
                match name {
                    "find" | "forEach" => V::Undefined,
                    "some" => V::Bool(false),
                    "every" => V::Bool(true),
                    _ => self.list(out)?,
                }
            }
            "reduce" => {
                let mut items = items.into_iter();
                let Some(mut sum) = args.get(1).cloned().or_else(|| items.next()) else { return self.fail("\"reduce\" of nothing") };
                for v in items {
                    sum = self.call(&first, vec![sum, v])?;
                }
                sum
            }
            "flat" => {
                let mut left = if let V::Num(n) = first { n } else { 1.0 };
                let mut out = items;
                while left >= 1.0 && out.iter().any(|v| matches!(v, V::Array(_))) {
                    let mut next = vec![];
                    for v in out {
                        if let V::Array(_) = v { next.extend(self.items(&v)?) } else { next.push(v) }
                    }
                    self.work(next.len())?;
                    out = next;
                    left -= 1.0;
                }
                self.list(out)?
            }
            "concat" => {
                let mut out = items;
                for a in args {
                    if let V::Array(_) = a { out.extend(self.items(a)?) } else { out.push(a.clone()) }
                }
                self.list(out)?
            }
            "join" | "toString" => {
                let by = if let V::Str(s) = &first { s.clone() } else { ",".into() };
                let out = self.join(i, &by)?;
                self.string(out)?
            }
            "slice" => {
                let (a, b) = (index(args.first(), items.len(), 0), index(args.get(1), items.len(), items.len()));
                self.list(items.get(a..b).unwrap_or_default().to_vec())?
            }
            "includes" => V::Bool(items.iter().any(|v| self.same(v, &first))),
            "indexOf" => V::Num(items.iter().position(|v| self.same(v, &first)).map_or(-1.0, |n| n as f64)),
            "at" => match &first {
                V::Num(n) if *n < 0.0 && -n > items.len() as f64 => V::Undefined,
                _ => items.get(index(args.first(), items.len(), 0)).cloned().unwrap_or(V::Undefined),
            },
            "push" | "unshift" => {
                let at = if name == "push" { items.len() } else { 0 };
                self.arrays[i].splice(at..at, args.iter().cloned());
                V::Num(self.arrays[i].len() as f64)
            }
            "reverse" | "toReversed" | "sort" | "toSorted" => {
                let mut out = items;
                if name.ends_with("everse") || name.ends_with("eversed") {
                    out.reverse();
                } else if args.is_empty() {
                    let mut keys = vec![];
                    for v in out {
                        keys.push((self.show(&v)?.encode_utf16().collect::<Vec<_>>(), v));
                    }
                    self.work(keys.len() * 20)?;
                    keys.sort_by(|a, b| a.0.cmp(&b.0));
                    out = keys.into_iter().map(|k| k.1).collect();
                } else {
                    return self.fail("\"sort\" with a function");
                }
                if name.starts_with("to") {
                    return self.list(out);
                }
                self.arrays[i] = out;
                V::Array(i)
            }
            "values" => self.list(items)?,
            "keys" => self.list((0..items.len()).map(|n| V::Num(n as f64)).collect())?,
            "entries" => {
                let mut out = vec![];
                for (n, v) in items.into_iter().enumerate() {
                    out.push(self.list(vec![V::Num(n as f64), v])?);
                }
                self.list(out)?
            }
            _ => return self.fail(format!("\"{name}\"")),
        })
    }

    fn text_method(&mut self, s: &str, name: &str, args: &[V]) -> Result<V> {
        self.work(s.len() / 16)?;
        let mut parts: Vec<String> = vec![];
        for a in args {
            parts.push(if matches!(a, V::Func(_) | V::Undefined) { String::new() } else { self.show(a)? });
        }
        let first = parts.first().cloned().unwrap_or_default();
        // Places count in UTF-16 units; other texts are rare in the calls that need them.
        let need_ascii = |m: &Self| if s.is_ascii() { Ok(()) } else { m.fail(format!("\"{name}\" of this text")) };
        let cut = |a: usize, b: usize| s.get(a..b).unwrap_or("").to_owned();
        let out = match name {
            "split" => {
                let list: Vec<V> = match args.first() {
                    None | Some(V::Undefined) => vec![text(s)],
                    Some(V::Regex(source, flags)) => {
                        if source.contains('(') && !source.contains("(?:") {
                            return self.fail("\"split\" with a group");
                        }
                        let (mut out, mut last) = (vec![], 0);
                        for (a, b) in self.matches(source, flags, s)? {
                            if b > a {
                                out.push(text(&s[last..a]));
                                last = b;
                            }
                        }
                        out.push(text(&s[last..]));
                        out
                    }
                    Some(_) if first.is_empty() => s.chars().map(|c| text(&c.to_string())).collect(),
                    Some(_) => s.split(&first).map(text).collect(),
                };
                return self.list(list);
            }
            "replace" | "replaceAll" => {
                let mut places = match args.first() {
                    Some(V::Regex(source, flags)) => {
                        let mut found = self.matches(source, flags, s)?;
                        if !flags.contains('g') {
                            found.truncate(1);
                        }
                        found
                    }
                    _ => s.match_indices(&first).map(|(i, m)| (i, i + m.len())).take(if name == "replace" { 1 } else { usize::MAX }).collect(),
                };
                places.retain(|p| p.1 <= s.len());
                let (mut out, mut last) = (String::new(), 0);
                for (a, b) in places {
                    out += &s[last..a];
                    match args.get(1) {
                        Some(f @ V::Func(_)) => {
                            let v = self.call(f, vec![text(&s[a..b])])?;
                            out += &self.show(&v)?;
                        }
                        Some(_) if parts[1].contains('$') => return self.fail("\"$\" in a replacement"),
                        Some(_) => out += &parts[1],
                        None => return self.fail("a replacement is missing"),
                    }
                    self.work(out.len() / 1000)?;
                    last = b;
                }
                out + &s[last..]
            }
            "trim" => s.trim_matches(crate::uni::is_js_space).to_owned(),
            "trimStart" => s.trim_start_matches(crate::uni::is_js_space).to_owned(),
            "trimEnd" => s.trim_end_matches(crate::uni::is_js_space).to_owned(),
            "toLowerCase" => s.to_lowercase(),
            "toUpperCase" => s.to_uppercase(),
            "includes" => return Ok(V::Bool(s.contains(&first))),
            "startsWith" => return Ok(V::Bool(s.starts_with(&first))),
            "endsWith" => return Ok(V::Bool(s.ends_with(&first))),
            "concat" => s.to_owned() + &parts.concat(),
            "repeat" => {
                let n = if let Some(V::Num(n)) = args.first() { n.max(0.0) as usize } else { 0 };
                self.work(s.len().saturating_mul(n) / 16)?;
                s.repeat(n)
            }
            "toString" | "valueOf" => s.to_owned(),
            "indexOf" => {
                need_ascii(self)?;
                return Ok(V::Num(s.find(&first).map_or(-1.0, |n| n as f64)));
            }
            "slice" => {
                need_ascii(self)?;
                cut(index(args.first(), s.len(), 0), index(args.get(1), s.len(), s.len()))
            }
            "charAt" | "at" => {
                need_ascii(self)?;
                let i = index(args.first(), s.len(), 0);
                cut(i, i + 1)
            }
            _ => return self.fail(format!("\"{name}\"")),
        };
        self.string(out)
    }

    fn value_of(&mut self, v: &Value) -> Result<V> {
        Ok(match v {
            Value::Null => V::Null,
            Value::Bool(b) => V::Bool(*b),
            Value::Number(n) => V::Num(n.as_f64().unwrap_or(f64::NAN)),
            Value::String(s) => self.string(s.clone())?,
            Value::Array(a) => {
                let items = a.iter().map(|v| self.value_of(v)).collect::<Result<_>>()?;
                self.list(items)?
            }
            Value::Object(o) => {
                let items = o.iter().map(|(k, v)| Ok((k.as_str().into(), self.value_of(v)?))).collect::<Result<_>>()?;
                self.object(items)?
            }
        })
    }

    /// The value as settings; `None` for what JSON leaves out.
    fn json(&mut self, v: &V, depth: usize) -> Result<Option<Value>> {
        self.work(0)?;
        if depth > 100 {
            return self.fail("its value is nested too deeply");
        }
        Ok(Some(match v {
            V::Undefined => return Ok(None),
            V::Null => Value::Null,
            V::Bool(b) => Value::Bool(*b),
            V::Num(n) if n.fract() == 0.0 && n.abs() < 9e15 => Value::from(*n as i64),
            V::Num(n) => Value::from(*n),
            V::Str(s) => Value::String(s.to_string()),
            V::Url(s) => Value::String(from_url(s).unwrap_or_else(|| s.to_string())),
            V::Regex(s, f) => Value::String(format!("{LITERAL}/{s}/{f}")),
            V::Array(i) | V::Set(i) => {
                let mut out = vec![];
                for v in self.items(&V::Array(*i))? {
                    out.push(self.json(&v, depth + 1)?.unwrap_or(Value::Null));
                }
                Value::Array(out)
            }
            V::Object(_) => {
                let mut out = serde_json::Map::new();
                for (k, v) in self.pairs(v)? {
                    if let Some(v) = self.json(&v, depth + 1)? {
                        out.insert(k.to_string(), v);
                    }
                }
                Value::Object(out)
            }
            V::Func(_) | V::Native(_) | V::Method(..) => Value::String("[function]".into()),
        }))
    }
}

/// Message that already has the place where something went wrong.
#[derive(Debug)]
struct Located(String);

impl std::fmt::Display for Located {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Located {}

/// Settings of a file, and the files that were read for them.
pub fn load(path: &Path, resolve: Resolve) -> (Result<Value>, Vec<PathBuf>) {
    let mut m = Machine {
        arrays: vec![],
        objects: vec![],
        funcs: vec![],
        scopes: vec![],
        modules: Default::default(),
        files: vec![],
        steps: 0,
        depth: 0,
        resolve,
        file: path.to_owned(),
        at: 0,
    };
    let mut run = || {
        let mut v = m.module(path)?;
        for _ in 0..2 {
            if let V::Object(i) = &v
                && let Some(p) = m.objects[*i].iter().find(|p| &*p.0 == "default")
                && !matches!(p.1, V::Undefined | V::Null)
            {
                v = p.1.clone();
            }
        }
        if let V::Func(_) = v {
            v = m.call(&v, vec![])?;
        }
        match m.json(&v, 0)? {
            Some(v @ Value::Object(_)) => Ok(v),
            _ => bail!("{} does not export settings", path.show()),
        }
    };
    let value = run();
    (value, m.files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(name: &str, text: &str) -> Result<Value> {
        let dir = std::env::temp_dir().join(format!("cspell-rs-js-{}-{:?}", std::process::id(), std::thread::current().id()));
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join(name), text)?;
        std::fs::write(dir.join("words.txt"), "one\ntwo # x\n\nthree\n")?;
        std::fs::write(dir.join("data.json"), r#"{"words": ["json"]}"#)?;
        std::fs::write(dir.join("more.cjs"), "exports.list = ['more']; exports.twice = (x) => { const y = x + x; return y }")?;
        let out = load(&dir.join(name), &|_, _| None).0;
        std::fs::remove_dir_all(&dir)?;
        out
    }

    #[test]
    fn modules() {
        let text = r#"
            // @ts-check
            import { defineConfig } from 'cspell';
            import fs from "node:fs";
            import data from './data.json' with { type: 'json' };
            import { list as more, twice } from './more.cjs';
            const words = fs.readFileSync(new URL('./words.txt', import.meta.url), 'utf8').split(/\r?\n/).map((l) => l.replace(/#.*$/, '').trim()).filter(Boolean);
            const { a, ...rest } = { a: 1, b: 2, c: [3] };
            for (const w of ['x', 'y']) { if (w !== 'x') words.push(`${w}${a + 1}`); }
            export default defineConfig({
                version: '0.2', words: [...words, ...data.words, ...more, twice('ab')], rest,
                patterns: [{ name: 'p', pattern: /a\/[/]b/giu }], none: undefined, ['k' + 1]: words.length > 3 ? 'many' : 'few', deep: rest?.zz?.y ?? null,
            });
        "#;
        let want = json!({
            "version": "0.2", "words": ["one", "two", "three", "y2", "json", "more", "abab"], "rest": {"b": 2, "c": [3]},
            "patterns": [{"name": "p", "pattern": "\u{1}/a\\/[/]b/giu"}], "k1": "many", "deep": null
        });
        assert_eq!(run("a.mjs", text).unwrap(), want);
    }

    #[test]
    fn typescript() {
        let text = r#"
            import type { CSpellSettings } from '@cspell/cspell-types';
            import { type Foo, defineConfig } from 'cspell';
            type A<T> = { x: T[] } | "s";
            interface B extends C<D> { y?: () => void }
            export const words: ReadonlyArray<string> = ['a', 'b'] as const;
            const up = (w: string, n?: number): string => w.toUpperCase();
            const config = { words: words.map(up), ignoreWords: [...new Set<string>(['z', 'z'])]!, n: (1 + 2) * 3 } satisfies CSpellSettings;
            export default config as CSpellSettings;
        "#;
        assert_eq!(run("a.ts", text).unwrap(), json!({"words": ["A", "B"], "ignoreWords": ["z"], "n": 9}));
        assert_eq!(run("b.cjs", "'use strict'\nmodule.exports = async function () { return { words: ['q'] } }").unwrap(), json!({"words": ["q"]}));
    }

    #[test]
    fn gives_up() {
        for (text, part) in [
            ("import cp from 'node:child_process'; export default {}", "1:1 Cannot find package"),
            ("const x = {};\nexport default { a: fetch('x') }", "2:21 \"fetch\" is not known"),
            ("const f = () => f(); export default f()", "nested too deeply"),
            ("let s = 'aaaaaaaaaaaaaaaa'; const g = [...'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa']; for (const a of g) s += s; export default {}", "too much work"),
            ("let a = []; for (const i of 'x'.repeat(9000)) a = [a]; export default { a }", "nested too deeply"),
            ("const a = {}; a.a = a; export default a", "nested too deeply"),
            ("export default { a: 1", "expected \"}\""),
            ("while (true) {}", "\"while\""),
        ] {
            let e = run("a.js", text).unwrap_err().to_string();
            assert!(e.contains(part), "{text}: {e}");
        }
        assert!(run("a.js", &format!("export default {}1{}", "[".repeat(5000), "]".repeat(5000))).is_err());
        assert!(run("a.js", &format!("export default {{ a: 1{} }}", " + 1".repeat(100_000))).is_err());
    }
}
