//! Adds a word to a configuration file or word list, and leaves the rest of the text as it is.
use crate::paths::PathText;
use crate::config::{is_script, parse_text};
use anyhow::{Result, anyhow, bail};
use serde_json::Value;
use std::path::Path;

/// Reads just enough JSON or TOML to find the places of values.
struct Scan<'a> {
    text: &'a str,
    toml: bool,
}

impl Scan<'_> {
    fn at(&self, i: usize) -> u8 {
        self.text.as_bytes().get(i).copied().unwrap_or(0)
    }

    fn space(&self, mut i: usize) -> usize {
        loop {
            let rest = &self.text[i..];
            let line = if self.toml { "#" } else { "//" };
            if rest.starts_with(|c: char| c.is_whitespace() || c == '\u{feff}') {
                i += rest.chars().next().unwrap().len_utf8();
            } else if rest.starts_with(line) {
                i += rest.find('\n').unwrap_or(rest.len());
            } else if !self.toml && rest.starts_with("/*") {
                i += rest.find("*/").map_or(rest.len(), |e| e + 2);
            } else {
                return i;
            }
        }
    }

    /// End of the value that starts at `i`.
    fn value(&self, i: usize) -> Option<usize> {
        match self.at(i) {
            q @ (b'"' | b'\'') => {
                let mut e = i + 1;
                loop {
                    match self.at(e) {
                        0 if e >= self.text.len() => return None,
                        b'\\' if q == b'"' => e += 2,
                        c if c == q => return Some(e + 1),
                        _ => e += 1,
                    }
                }
            }
            b'[' | b'{' => {
                let mut e = self.space(i + 1);
                while !matches!(self.at(e), b']' | b'}') {
                    e = if matches!(self.at(e), b',' | b':' | b'=') { e + 1 } else { self.value(e)? };
                    e = self.space(e);
                }
                Some(e + 1)
            }
            _ => {
                let end = self.text[i..].find(|c: char| c.is_whitespace() || ",:=]}[{#/\"'".contains(c)).unwrap_or(0);
                (end > 0).then_some(i + end)
            }
        }
    }

    /// Start and end of each value of an array, or of each `key: value` of an object, and the place of the closing bracket.
    fn items(&self, open: usize) -> Option<(Vec<(usize, usize, usize)>, usize)> {
        let object = self.at(open) == b'{';
        let mut out = vec![];
        let mut i = self.space(open + 1);
        while !matches!(self.at(i), b']' | b'}') {
            let start = i;
            let mut value = i;
            let mut end = self.value(i)?;
            if object {
                let colon = self.space(end);
                if self.at(colon) != b':' {
                    return None;
                }
                value = self.space(colon + 1);
                end = self.value(value)?;
            }
            out.push((start, value, end));
            i = self.space(end);
            if self.at(i) == b',' {
                i = self.space(i + 1);
            }
        }
        Some((out, i))
    }

    fn member(&self, object: usize, key: &str) -> Option<Option<usize>> {
        let (items, _) = self.items(object)?;
        let name = |start: usize| serde_json::from_str::<String>(&self.text[start..self.value(start)?]).ok();
        Some(items.iter().rev().find(|i| name(i.0).as_deref() == Some(key)).map(|i| i.1))
    }

    /// Text with one more item at the end of an array or object.
    fn append(&self, open: usize, item: &str) -> Option<String> {
        let (items, close) = self.items(open)?;
        let text = self.text;
        let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let Some(&(start, _, end)) = items.last() else {
            let inside = if self.at(open) == b'{' { format!("{eol}  {item}{eol}") } else { item.to_owned() };
            let after = if text[open + 1..close].trim().is_empty() { close } else { open + 1 };
            return Some(format!("{}{inside}{}", &text[..=open], &text[after..]));
        };
        let next = self.space(end);
        let comma = self.at(next) == b',';
        let line = text[..start].rfind('\n').map_or(0, |n| n + 1);
        let indent = &text[line..start];
        let line_end = text[end..close].find('\n').map(|n| end + n - text[..end + n].ends_with('\r') as usize);
        match line_end {
            // One item on each line; the comment of the last one stays with it.
            Some(line_end) if indent.trim().is_empty() && (!comma || next < line_end) => {
                let (a, b) = if comma { ("", ",") } else { (",", "") };
                Some(format!("{}{a}{}{eol}{indent}{item}{b}{}", &text[..end], &text[end..line_end], &text[line_end..]))
            }
            _ => {
                let end = if comma { next + 1 } else { end };
                Some(format!("{}{} {item}{}", &text[..end], if comma { "" } else { "," }, &text[end..]))
            }
        }
    }
}

fn json(text: &str, package: bool, key: &str, word: &str) -> Option<String> {
    let scan = Scan { text, toml: false };
    let mut object = scan.space(0);
    let word = Value::from(word).to_string();
    if package {
        object = scan.member(object, "cspell")??;
    }
    if scan.at(object) != b'{' {
        return None;
    }
    match scan.member(object, key)? {
        Some(list) if scan.at(list) == b'[' => scan.append(list, &word),
        Some(_) => None,
        None => scan.append(object, &format!("\"{key}\": [{word}]")),
    }
}

fn toml(text: &str, key: &str, word: &str) -> Option<String> {
    let scan = Scan { text, toml: true };
    let word = Value::from(word).to_string();
    let mut i = scan.space(0);
    while i < text.len() && scan.at(i) != b'[' {
        let end = scan.value(i)?;
        let name = &text[i..end];
        // Dotted keys are skipped as one name.
        let value = scan.space(scan.space(end) + 1);
        if name == key {
            return if scan.at(value) == b'[' { scan.append(value, &word) } else { None };
        }
        i = scan.space(scan.value(value)?);
    }
    Some(format!("{}{key} = [{word}]\n{}", &text[..i], &text[i..]))
}

fn yaml(text: &str, key: &str, word: &str) -> Option<String> {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let word = yaml_text(word);
    let mut at = 0;
    let mut lines = text.split_inclusive('\n').map(|l| {
        at += l.len();
        (at - l.len(), l)
    });
    let names = [format!("{key}:"), format!("\"{key}\":"), format!("'{key}':")];
    let end_of = |start: usize, l: &str| start + l.trim_end_matches(['\n', '\r']).len();
    let found = lines.by_ref().find_map(|(start, l)| names.iter().find_map(|n| l.strip_prefix(n.as_str())).map(|rest| (start, l, rest)));
    let Some((start, line, rest)) = found else {
        let gap = if text.is_empty() || text.ends_with('\n') { "" } else { eol };
        return Some(format!("{text}{gap}{key}:{eol}  - {word}{eol}"));
    };
    let rest = rest.trim();
    if rest.starts_with('[') {
        let open = start + line.find('[')?;
        let close = open + text[open..].find(']')?;
        let before = text[..close].trim_end_matches([' ', '\n', '\r', ',']);
        let gap = if before.ends_with('[') { "" } else { ", " };
        return Some(format!("{before}{gap}{word}{}", &text[close..]));
    }
    if !rest.is_empty() && !rest.starts_with('#') {
        return None;
    }
    let mut last = (end_of(start, line), "  ");
    for (start, l) in lines {
        let item = l.trim_start_matches(' ');
        if item.starts_with("- ") {
            last = (end_of(start, l), &l[..l.len() - item.len()]);
        } else if !item.trim().is_empty() && !item.starts_with('#') {
            break;
        }
    }
    Some(format!("{}{eol}{}- {word}{}", &text[..last.0], last.1, &text[last.0..]))
}

/// A change of a configuration file.
pub enum Change<'a> {
    /// Gives a setting a value.
    Set(&'a str, &'a str),
    /// Adds the missing items to a list.
    Push(&'a str, &'a [String]),
}

/// Text that YAML reads as this string.
fn yaml_text(text: &str) -> String {
    let path = text.strip_prefix("../").or(text.strip_prefix("./")).unwrap_or(text);
    let plain = path.starts_with(char::is_alphabetic) && path.chars().all(|c| c.is_alphanumeric() || "./_-".contains(c));
    let word = ["true", "false", "null", "yes", "no", "on", "off", "y", "n"].contains(&text.to_lowercase().as_str());
    if plain && !word { text.to_owned() } else { Value::from(text).to_string() }
}

fn json_change(text: &str, package: bool, key: &str, value: &Value, comment: Option<&str>) -> Option<String> {
    let scan = Scan { text, toml: false };
    let mut object = scan.space(0);
    if package {
        object = scan.member(object, "cspell")??;
    }
    if scan.at(object) != b'{' {
        return None;
    }
    if let Some(at) = scan.member(object, key)? {
        return Some(format!("{}{value}{}", &text[..at], &text[scan.value(at)?..]));
    }
    let start = scan.items(object)?.0.last().map(|i| i.0);
    let indent = start.map_or("  ", |s| &text[text[..s].rfind('\n').map_or(0, |n| n + 1)..s]);
    // Everything stays on one line if it is so already.
    if !indent.trim().is_empty() || indent.is_empty() {
        return scan.append(object, &format!("\"{key}\": {value}"));
    }
    let unit = &indent[..indent.len() / if package { 2 } else { 1 }];
    let mut pretty = vec![];
    let mut out = serde_json::Serializer::with_formatter(&mut pretty, serde_json::ser::PrettyFormatter::with_indent(unit.as_bytes()));
    serde::Serialize::serialize(value, &mut out).ok()?;
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let line = format!("{eol}{indent}");
    let comment = comment.map_or(String::new(), |c| format!("// {c}{line}"));
    scan.append(object, &format!("{comment}\"{key}\": {}", String::from_utf8(pretty).ok()?.replace('\n', &line)))
}

fn toml_change(text: &str, key: &str, value: &Value, comment: Option<&str>) -> Option<String> {
    let scan = Scan { text, toml: true };
    let mut i = scan.space(0);
    while i < text.len() && scan.at(i) != b'[' {
        let end = scan.value(i)?;
        let at = scan.space(scan.space(end) + 1);
        if &text[i..end] == key {
            return Some(format!("{}{value}{}", &text[..at], &text[scan.value(at)?..]));
        }
        i = scan.space(scan.value(at)?);
    }
    let gap = if text[..i].is_empty() || text[..i].ends_with('\n') { "" } else { "\n" };
    let comment = comment.map_or(String::new(), |c| format!("# {c}\n"));
    Some(format!("{}{gap}{comment}{key} = {value}\n{}", &text[..i], &text[i..]))
}

fn yaml_change(text: &str, key: &str, value: &Value, comment: Option<&str>) -> Option<String> {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let item = |v: &Value| v.as_str().map_or_else(|| v.to_string(), yaml_text);
    let new = match value {
        Value::Array(a) => a.iter().map(|v| format!("{eol}  - {}", item(v))).collect(),
        v => format!(" {}", item(v)),
    };
    let names = [format!("{key}:"), format!("\"{key}\":"), format!("'{key}':")];
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        if let Some(name) = names.iter().find(|n| line.starts_with(n.as_str())) {
            let body = line.trim_end_matches(['\n', '\r']);
            let old = &body[name.len()..];
            let note = old.find(" #").map_or("", |i| &old[old[..i].trim_end().len()..]);
            let (first, rest) = new.split_once(eol).map_or((&*new, String::new()), |(a, b)| (a, format!("{eol}{b}")));
            return Some(format!("{}{name}{first}{note}{rest}{}", &text[..at], &text[at + body.len()..]));
        }
        at += line.len();
    }
    let gap = if text.is_empty() || text.ends_with('\n') { "" } else { eol };
    let comment = comment.map_or(String::new(), |c| format!("# {c}{eol}"));
    Some(format!("{text}{gap}{comment}{key}:{new}{eol}"))
}

/// Changes a configuration file. The comment is for a setting that was not there before.
pub fn change(path: &Path, text: &str, change: &Change, comment: Option<&str>) -> Result<String> {
    let (key, value) = match change {
        Change::Set(key, value) => (*key, Value::from(*value)),
        Change::Push(key, items) => {
            let known = parse_text(path, text)?;
            match &known[key] {
                Value::Array(_) => return items.iter().try_fold(text.to_owned(), |t, item| add_to_config(path, &t, key, item)),
                old => {
                    let mut list: Vec<Value> = old.as_str().map(Value::from).into_iter().collect();
                    for item in items.iter().map(|i| Value::from(i.as_str())) {
                        if !list.contains(&item) {
                            list.push(item);
                        }
                    }
                    (*key, Value::Array(list))
                }
            }
        }
    };
    let failed = || anyhow!("Could not change \"{key}\" in {}", path.show());
    if is_script(path) {
        bail!("{} is a program, so it cannot be changed", path.show());
    }
    let mut expected = parse_text(path, text)?;
    expected.as_object_mut().ok_or_else(failed)?.insert(key.to_owned(), value.clone());
    let new = match path.extension().unwrap_or_default().to_string_lossy().to_lowercase().as_str() {
        "yaml" | "yml" => yaml_change(if text.trim() == "{}" { "" } else { text }, key, &value, comment),
        "toml" => toml_change(text, key, &value, comment),
        _ => json_change(text, path.file_name().is_some_and(|n| n == "package.json"), key, &value, comment),
    };
    new.filter(|new| parse_text(path, new).is_ok_and(|v| v == expected)).ok_or_else(failed)
}

/// Puts the comment that tells editors the schema at the start of a YAML file.
pub fn set_yaml_schema(text: &str, schema: &str, alone: bool) -> String {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let text: String = text.split_inclusive('\n').filter(|l| !l.starts_with("# yaml-language-server: $schema=")).collect();
    let gap = if text.starts_with('#') && !alone || text.starts_with(eol) { "" } else { eol };
    format!("# yaml-language-server: $schema={schema}{eol}{gap}{text}")
}

/// Text without its comments; the settings stay the same.
pub fn remove_comments(path: &Path, text: &str) -> Result<String> {
    let ext = path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
    let data = ["yaml", "yml", "toml"].contains(&&*ext);
    let mut out = String::new();
    if data {
        let value = parse_text(path, text)?;
        // A `#` can be part of a text, so each cut is tried.
        let mut rest = text.to_owned();
        let mut at = 0;
        let mut tries = 0;
        while let Some(i) = rest[at..].find('#').map(|i| at + i) {
            tries += 1;
            if tries > 2000 {
                bail!("{} has too many comments", path.show());
            }
            let end = rest[i..].find(['\r', '\n']).map_or(rest.len(), |n| i + n);
            let line = rest[..i].rfind('\n').map_or(0, |n| n + 1);
            let (from, to) = if rest[line..i].trim().is_empty() {
                (line, rest[end..].find('\n').map_or(rest.len(), |n| end + n + 1))
            } else {
                (line + rest[line..i].trim_end().len(), end)
            };
            let new = format!("{}{}", &rest[..from], &rest[to..]);
            if parse_text(path, &new).is_ok_and(|v| v == value) {
                (rest, at) = (new, from);
            } else {
                at = i + 1;
            }
        }
        return Ok(rest);
    }
    let scan = Scan { text, toml: false };
    let mut i = 0;
    while i < text.len() {
        let c = text[i..].chars().next().unwrap();
        if c == '"' {
            let end = scan.value(i).unwrap_or(text.len());
            out.push_str(&text[i..end]);
            i = end;
        } else if text[i..].starts_with("//") || text[i..].starts_with("/*") {
            let end = if text[i + 1..].starts_with('/') { text[i..].find(['\r', '\n']).map(|n| i + n) } else { text[i..].find("*/").map(|n| i + n + 2) }.unwrap_or(text.len());
            let line = out.rfind('\n').map_or(0, |n| n + 1);
            let after = &text[end..];
            let line_end = after.find('\n').unwrap_or(after.len());
            let alone = after[..line_end].trim().is_empty();
            if alone && out[line..].trim().is_empty() {
                out.truncate(line);
                i = (end + line_end + 1).min(text.len());
            } else {
                if alone {
                    out.truncate(line + out[line..].trim_end().len());
                }
                i = end;
            }
        } else {
            out.push(c);
            i += c.len_utf8();
        }
    }
    if parse_text(path, &out)? != parse_text(path, text)? {
        bail!("Could not remove the comments of {}", path.show());
    }
    Ok(out)
}

/// Adds `word` to the list `key` of a configuration file. The result is read again to be sure that nothing else changed.
pub fn add_to_config(path: &Path, text: &str, key: &str, word: &str) -> Result<String> {
    let failed = || anyhow!("Could not add \"{word}\" to {}", path.show());
    let mut expected = parse_text(path, text)?;
    let list = expected.as_object_mut().ok_or_else(failed)?.entry(key).or_insert_with(|| Value::Array(vec![]));
    let list = list.as_array_mut().ok_or_else(failed)?;
    if list.iter().any(|w| w == word) {
        return Ok(text.to_owned());
    }
    list.push(word.into());
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let new = match path.extension().unwrap_or_default().to_string_lossy().to_lowercase().as_str() {
        "yaml" | "yml" => yaml(text, key, word),
        "toml" => toml(text, key, word),
        _ => json(text, name == "package.json", key, word),
    }
    .ok_or_else(failed)?;
    if parse_text(path, &new).ok() != Some(expected) {
        bail!(failed());
    }
    Ok(new)
}

/// Adds a line to a word list.
pub fn add_to_list(text: &str, word: &str) -> String {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    if text.lines().any(|l| l.trim() == word) {
        return text.to_owned();
    }
    let gap = if text.is_empty() || text.ends_with('\n') { "" } else { eol };
    format!("{text}{gap}{word}{eol}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(name: &str, text: &str) -> String {
        add_to_config(Path::new(name), text, "words", "foo").unwrap()
    }

    #[test]
    fn json() {
        assert_eq!(add("cspell.json", "{}"), "{\n  \"words\": [\"foo\"]\n}");
        assert_eq!(add("cspell.json", "{\"words\": []}"), "{\"words\": [\"foo\"]}");
        assert_eq!(add("cspell.json", "{\"words\": [\"a\", \"b\"]}"), "{\"words\": [\"a\", \"b\", \"foo\"]}");
        assert_eq!(add("cspell.json", "{\n  \"language\": \"en\" // x\n}\n"), "{\n  \"language\": \"en\", // x\n  \"words\": [\"foo\"]\n}\n");
        assert_eq!(add("cspell.json", "{ \"words\": [\n    \"a\", // one\n    \"b\" // two, ]\n  ] }"), "{ \"words\": [\n    \"a\", // one\n    \"b\", // two, ]\n    \"foo\"\n  ] }");
        assert_eq!(add("cspell.jsonc", "{\r\n\t\"words\": [\r\n\t\t\"a\",\r\n\t],\r\n}"), "{\r\n\t\"words\": [\r\n\t\t\"a\",\r\n\t\t\"foo\",\r\n\t],\r\n}");
        assert_eq!(add("cspell.json", "/* \"words\": [] */ {\"x\": {\"words\": []}, \"words\": [\"foo\"]}"), "/* \"words\": [] */ {\"x\": {\"words\": []}, \"words\": [\"foo\"]}");
        assert_eq!(add("package.json", "{\"name\": \"p\", \"cspell\": {\"words\": [\"}\\\"\"]}}"), "{\"name\": \"p\", \"cspell\": {\"words\": [\"}\\\"\", \"foo\"]}}");
        assert!(add_to_config(Path::new("cspell.json"), "{\"words\": 1}", "words", "foo").is_err());
        assert!(add_to_config(Path::new("cspell.json"), "{\"words\": [", "words", "foo").is_err());
    }

    #[test]
    fn yaml() {
        assert_eq!(add("cspell.yaml", ""), "words:\n  - foo\n");
        assert_eq!(add("cspell.yaml", "language: en"), "language: en\nwords:\n  - foo\n");
        assert_eq!(add("cspell.yaml", "words:\n- a # x\n\n# note\nlanguage: en\n"), "words:\n- a # x\n- foo\n\n# note\nlanguage: en\n");
        assert_eq!(add("cspell.yaml", "words:\n    - a\n    - b"), "words:\n    - a\n    - b\n    - foo");
        assert_eq!(add("cspell.yaml", "words: [a, b]\nx: 1\n"), "words: [a, b, foo]\nx: 1\n");
        assert_eq!(add("cspell.yaml", "words: []\n"), "words: [foo]\n");
        assert!(add_to_config(Path::new("cspell.yaml"), "words: &w\n  - a\n", "words", "foo").is_err());
    }

    #[test]
    fn toml() {
        assert_eq!(add("cspell.config.toml", "language = \"en\"\n"), "language = \"en\"\nwords = [\"foo\"]\n");
        assert_eq!(add("cspell.config.toml", "words = [\n  'a', # x ]\n]\n[[overrides]]\nwords = []\n"), "words = [\n  'a', # x ]\n  \"foo\",\n]\n[[overrides]]\nwords = []\n");
        assert_eq!(add("cspell.config.toml", "[[overrides]]\nwords = []\n"), "words = [\"foo\"]\n[[overrides]]\nwords = []\n");
    }

    #[test]
    fn changes() {
        let run = |name: &str, text: &str, c: Change| change(Path::new(name), text, &c, Some("note")).unwrap();
        let list = ["./a.json".to_owned()];
        assert_eq!(run("c.yaml", "import: ./b.yaml # x\nlanguage: en\n", Change::Push("import", &list)), "import: # x\n  - ./b.yaml\n  - ./a.json\nlanguage: en\n");
        assert_eq!(run("c.yaml", "language: 'en' # x\nx: 1", Change::Set("language", "fr")), "language: fr # x\nx: 1");
        assert_eq!(run("c.yaml", "{}\n", Change::Set("language", "no")), "# note\nlanguage: \"no\"\n");
        assert_eq!(run("c.jsonc", "{\n\t\"a\": 1, // z\n}", Change::Push("import", &list)), "{\n\t\"a\": 1, // z\n\t// note\n\t\"import\": [\n\t\t\"./a.json\"\n\t],\n}");
        assert_eq!(run("c.json", "{\"language\": \"en\", \"import\": \"b\"}", Change::Set("language", "fr")), "{\"language\": \"fr\", \"import\": \"b\"}");
        assert_eq!(run("c.toml", "words = []\n[[overrides]]\nlanguage = 'a'\n", Change::Set("language", "fr")), "words = []\n# note\nlanguage = \"fr\"\n[[overrides]]\nlanguage = 'a'\n");
        assert!(change(Path::new("c.js"), "", &Change::Set("language", "fr"), None).is_err());
        // A value that goes on in the next lines is not changed in part.
        assert!(change(Path::new("c.yaml"), "language: >\n  en\nx: 1\n", &Change::Set("language", "fr"), None).is_err());
    }

    #[test]
    fn comments() {
        let clean = |name: &str, text: &str| remove_comments(Path::new(name), text).unwrap();
        assert_eq!(clean("c.json", "{ // a\n  /* b */\n  \"x//\": \"/*\" /* c */, // d\n}"), "{\n  \"x//\": \"/*\" ,\n}");
        assert_eq!(clean("c.yaml", "# a\nx: 'b # c' # d\ny: |\n  # e\nz: #f\n  - g#h\n"), "x: 'b # c'\ny: |\n  # e\nz:\n  - g#h\n");
        assert_eq!(clean("c.toml", "# a\nx = \"#b\" # c\n"), "x = \"#b\"\n");
    }

    #[test]
    fn lists() {
        assert_eq!(add_to_list("a\nb", "foo"), "a\nb\nfoo\n");
        assert_eq!(add_to_list("foo\n", "foo"), "foo\n");
    }
}
