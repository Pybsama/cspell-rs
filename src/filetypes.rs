//! File type detection from file names, see `@cspell/filetypes`.
use crate::bundled::FILE_TYPES;
use regex::Regex;
use rustc_hash::FxHashMap;
use serde_json::Value;
use std::sync::LazyLock;

struct Tables {
    by_name: FxHashMap<String, Vec<String>>,
    names: Vec<(Regex, String)>,
    paths: Vec<(Regex, String)>,
    /// Types cspell never checks: binary and generated files.
    binary: Vec<String>,
}

fn wildcard(s: &str) -> String {
    s.replace("**", "*").chars().map(|c| if c == '*' { ".*".to_owned() } else { regex::escape(&c.to_string()) }).collect()
}

fn path_pattern(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        let (piece, len) = match c {
            _ if rest.starts_with("**/") => ("(?:.*/)?".to_owned(), 3),
            _ if rest.starts_with("**") => (".*".to_owned(), 2),
            '*' => ("[^/]*".to_owned(), 1),
            '?' => ("[^/]".to_owned(), 1),
            c => (regex::escape(&c.to_string()), c.len_utf8()),
        };
        out += &piece;
        rest = &rest[len..];
    }
    out
}

static TABLES: LazyLock<Tables> = LazyLock::new(|| {
    let defs: Vec<Value> = serde_json::from_str(FILE_TYPES).unwrap();
    let mut t = Tables {
        by_name: FxHashMap::default(),
        names: vec![],
        paths: vec![],
        binary: ["binary", "image", "video", "fonts", "map", "lock", "pdf", "cache_files", "rsa", "pem", "trie", "log"].map(str::to_owned).to_vec(),
    };
    for def in &defs {
        let id = def["id"].as_str().unwrap().to_owned();
        let list = |k: &str| def[k].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>();
        if def["format"] == "Binary" {
            t.binary.push(id.clone());
        }
        let (paths, names): (Vec<_>, Vec<_>) = list("filenames").into_iter().partition(|f| f.contains('/'));
        for name in list("extensions").iter().chain(&names) {
            let ids = t.by_name.entry(name.clone()).or_default();
            if !ids.contains(&id) {
                ids.push(id.clone());
            }
        }
        let globs: Vec<String> = names.iter().filter(|n| n.contains('*')).map(|n| format!("^{}$", wildcard(n))).collect();
        if !globs.is_empty() {
            t.names.push((Regex::new(&globs.join("|")).unwrap(), id.clone()));
        }
        if !paths.is_empty() {
            let all: Vec<String> = paths.iter().map(|p| path_pattern(p)).collect();
            t.paths.push((Regex::new(&format!("(?:^|/)(?:{})$", all.join("|"))).unwrap(), id));
        }
    }
    t
});

fn find(path: &str) -> Vec<String> {
    let t = &*TABLES;
    let matching = |list: &[(Regex, String)], text: &str| list.iter().filter(|(r, _)| r.is_match(text)).map(|(_, id)| id.clone()).collect::<Vec<_>>();
    let ids = matching(&t.paths, path);
    if !ids.is_empty() {
        return ids;
    }
    let name = path.rsplit('/').next().unwrap();
    if let Some(ids) = t.by_name.get(name) {
        return ids.clone();
    }
    let ids = matching(&t.names, name);
    if !ids.is_empty() {
        return ids;
    }
    name.match_indices('.').find_map(|(i, _)| t.by_name.get(&name[i..])).cloned().unwrap_or_default()
}

/// Language ids of a file; empty when unknown.
pub fn language_ids(path: &str) -> Vec<String> {
    let ids = find(path);
    if ids.is_empty() { find(&path.to_lowercase()) } else { ids }
}

pub fn is_binary(ids: &[String]) -> bool {
    ids.iter().any(|id| TABLES.binary.contains(id))
}
