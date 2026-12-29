//! What a run writes: when cached results are used again, and places that are never touched.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Real place of a folder, on Windows in the usual form.
fn real(dir: &Path) -> PathBuf {
    dir.canonicalize().unwrap().to_str().unwrap().trim_start_matches(r"\\?\").into()
}

struct Project(PathBuf);

impl Project {
    fn new(name: &str, files: &[(&str, &str)]) -> Project {
        let dir = std::env::temp_dir().join(format!("cspell-rs-cache-{}-{name}", std::process::id())).join("p");
        fs::create_dir_all(&dir).unwrap();
        let p = Project(real(&dir));
        files.iter().for_each(|(f, t)| p.write(f, t));
        p
    }

    fn write(&self, file: &str, text: &str) {
        let path = self.0.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.0.join(file)).unwrap_or_default()
    }

    fn run(&self, args: &str) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_cspell-rs")).args(["--no-progress", "--no-color", "."]).args(args.split_whitespace()).current_dir(&self.0).env("HOME", self.0.parent().unwrap()).env("USERPROFILE", self.0.parent().unwrap()).output().unwrap();
        assert!(matches!(out.status.code(), Some(0 | 1)), "{out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
    }

    /// Runs with the cache and without it: the problems have to be the same.
    fn expect(&self, args: &str, cached: usize) {
        let (with, without) = (self.run(&format!("--cache {args}")), self.run(&format!("--no-cache {args}")));
        let text = if cached == 0 { String::new() } else { format!(" ({cached} from cache)") };
        assert_eq!(with.replace(&text, ""), without);
        assert!(with.contains(&format!("{text}, Issues")), "expected {cached}: {with}");
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0.parent().unwrap());
    }
}

const CONFIG: &str = r#"{"import":["./base.yaml"],"dictionaryDefinitions":[{"name":"d","path":"./d.txt"}],"dictionaries":["d"]}"#;

fn project(name: &str) -> Project {
    let p = Project::new(name, &[("cspell.json", CONFIG), ("base.yaml", "words: [foox]\n"), ("d.txt", "barx\n"), ("a.md", "wrold foox barx bazx\n"), ("sub/b.md", "wrold foox Helo\n"), ("c.md", "fine\n")]);
    p.expect("", 0);
    p.expect("", 6);
    p
}

#[test]
fn changes() {
    let p = project("changes");
    p.write("a.md", "wrold\n");
    p.expect("", 5);
    p.write("base.yaml", "words: [other]\n");
    p.expect("", 0);
    p.write("d.txt", "bazx\n");
    p.expect("", 0);
    p.expect("--show-context", 6);
    p.write("sub/cspell.json", r#"{"words":["wrold"]}"#);
    p.expect("", 5);
    p.expect("", 7);
    fs::remove_file(p.0.join("sub/cspell.json")).unwrap();
    p.expect("", 5);
    for option in ["--locale en-GB", "--show-suggestions", "--report typos", "--language-id php", "--no-default-configuration", "--dictionary latex", "--max-file-size 10b", "--disable-dictionary d", "--no-config-search"] {
        p.expect(option, 0);
    }
    p.expect("--cache-strategy metadata", 0);
    p.expect("--cache-strategy metadata", 6);
    p.write("a.md", "wrold changed Helo\n");
    p.expect("--cache-strategy metadata", 5);
}

#[test]
fn moves_with_the_project() {
    let p = project("moves");
    let other = p.0.with_file_name("q");
    fs::rename(&p.0, &other).unwrap();
    let q = Project(other);
    q.expect("", 6);
    std::mem::forget(p);
}

#[test]
fn errors_are_shown_again() {
    let p = project("errors");
    fs::remove_file(p.0.join("d.txt")).unwrap();
    for _ in 0..2 {
        assert!(p.run("--cache").contains("Dictionary Error"));
    }
}

#[test]
fn damaged_cache() {
    let p = project("damaged");
    let good = p.read(".cspellcache");
    let more = good.replace("\"wrold\"", "\"wrold\\u001b]0;x\\u0007\"");
    let far = good.replace("[0,1,1,5,", "[99999999,1,1,5,").replace("[5,", "[18446744073709551615,");
    let list = [good[..good.len() / 2].to_owned(), "{\"cspell-rs-cache\":1}\n".to_owned() + &"[".repeat(100_000), String::new(), "[{}]".into(), far, more];
    for text in list {
        p.write(".cspellcache", &text);
        p.run("--cache --show-context --show-suggestions");
        p.write(".cspellcache", &text);
        p.run("--cache --show-context");
        p.run("--cache --reporter @cspell/cspell-json-reporter");
    }
    fs::write(p.0.join(".cspellcache"), [0xff, 0xfe, 0, b'\n', 1]).unwrap();
    assert!(p.run("--cache").contains("another file is there already"));
}

#[test]
fn other_files_are_left_alone() {
    let p = project("other");
    for location in ["a.md", "cspell.json"] {
        let before = p.read(location);
        let out = p.run(&format!("--cache --cache-location {location}"));
        assert!(out.contains("The cache was not saved: another file is there already") && out.contains("(wrold)"), "{out}");
        assert_eq!(p.read(location), before);
    }
    let report = |file: &str| p.write("r.json", &format!(r#"{{"reporters":["default",["@cspell/cspell-json-reporter",{{"outFile":"{file}"}}]]}}"#));
    report("a.md");
    let before = p.read("a.md");
    assert!(p.run("-c r.json").contains("another file is there already"));
    assert_eq!(p.read("a.md"), before);
    report("out/new.json");
    for _ in 0..2 {
        assert!(p.run("-c r.json").contains("(wrold)") && p.read("out/new.json").contains("\"wrold\""));
    }
}

#[test]
fn configuration_cannot_write_outside() {
    let p = project("outside");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("..", p.0.join("up")).unwrap();
        std::os::unix::fs::symlink("../new", p.0.join("dangling")).unwrap();
    }
    fs::create_dir_all(p.0.join(".git/hooks")).unwrap();
    // The folder above is the home folder here; a repository there does not make it part of the project.
    fs::create_dir_all(p.0.join("../.git")).unwrap();
    let outside = || {
        let mut names: Vec<_> = fs::read_dir(p.0.parent().unwrap()).unwrap().chain(fs::read_dir(p.0.join(".git/hooks")).unwrap()).map(|e| e.unwrap().file_name()).collect();
        names.sort();
        names
    };
    let before = outside();
    let absolute = p.0.with_file_name("new").to_str().unwrap().replace('\\', "/");
    let mut places = vec!["../new", "sub/../../new", "~/new", ".git/hooks/pre-commit", &absolute];
    if Path::new("/dev/null").exists() {
        places.extend(["up/new", "dangling"]);
    }
    for place in places {
        p.write("c.json", &format!(r#"{{"cache":{{"useCache":true,"cacheLocation":"{place}"}}}}"#));
        let out = p.run("-c c.json");
        assert!(out.contains("No cache: the place is outside the project") && out.contains("(wrold)"), "{place}: {out}");
        if !place.starts_with('~') && place != absolute {
            p.write("c.json", &format!(r#"{{"reporters":[["@cspell/cspell-json-reporter",{{"outFile":"{place}"}}]]}}"#));
            assert!(p.run("-c c.json").contains("the place is outside the project"), "{place}");
        }
    }
    assert_eq!(outside(), before);
    assert!(!p.run("--cache --cache-location ../new").contains("No cache"));
    assert!(p.0.with_file_name("new").is_file());
}
