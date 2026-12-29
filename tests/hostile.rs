//! Projects made to block or crash the program: every run has to end soon and still find the wrong word.
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn check(name: &str, files: &[(&str, &[u8])], expected: &str) {
    let dir = std::env::temp_dir().join(format!("cspell-rs-hostile-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    for (file, bytes) in files {
        fs::write(dir.join(file), bytes).unwrap();
    }
    run(&dir, name, expected);
    fs::remove_dir_all(&dir).unwrap();
}

fn run(dir: &Path, name: &str, expected: &str) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_cspell-rs")).args(["--no-progress", "--no-color", "."]).current_dir(dir).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_secs(20) {
            child.kill().unwrap();
            panic!("{name}: still running");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    assert!(out.status.code().is_some() && text.contains(expected), "{name}: {:?}\n{text}", out.status);
}

const WORD: &str = "Unknown word (wrold)";

fn config(name: &str, json: &str, text: &str) {
    check(name, &[("cspell.json", json.as_bytes()), ("a.txt", text.as_bytes())], WORD);
}

#[test]
fn regular_expressions() {
    let text = format!("{}! wrold\n", "a".repeat(40));
    config("backtracking", r#"{"ignoreRegExpList":["(?=a)(a+)+$(?!b)|(?=!)! x", "(a|aa)+\\1!(?=z)", "(a+)+$"]}"#, &text);
    check("directive", &[("a.txt", format!("cspell:ignoreRegExp /(?=a)(a+)+[!](?=z)/\n{text}").as_bytes())], WORD);
    let nested = format!("cspell:ignoreRegExp /{}a{}/\nwrold\n", "(".repeat(50_000), ")".repeat(50_000));
    check("nested-groups", &[("a.txt", nested.as_bytes())], WORD);
}

#[test]
fn globs() {
    let deep = |a: &str, n: usize| format!("{}a{}", a.repeat(n), ")".repeat(n));
    let list = ["*a".repeat(40) + "b", "**/".repeat(40) + "x", "+(+(+(a|b)|c)|d)z".to_owned(), deep("+(", 3000), "?(a)".repeat(2000), "{".repeat(20_000)];
    let json = format!("{{\"ignorePaths\":[{}]}}", list.map(|g| format!("\"{g}\"")).join(","));
    let name = format!("{}.txt", "a".repeat(80));
    check("globs", &[("cspell.json", json.as_bytes()), (&name, b"wrold\n")], WORD);
    let ignore = "*a".repeat(40) + "b\n";
    check("gitignore", &[("cspell.json", br#"{"useGitignore":true}"#), (".gitignore", ignore.as_bytes()), (&name, b"wrold\n")], WORD);
}

#[test]
fn dictionaries() {
    let json = |path: &str, kind: &str| format!(r#"{{"dictionaryDefinitions":[{{"name":"d","path":"{path}","kind":"{kind}"}}],"dictionaries":["d"]}}"#);
    let head = "#!/usr/bin/env cspell-trie reader\nTrieXv1\nbase=10\n*\n";
    let many: String = (0..60).map(|i| format!("a{i},b{i}\n")).collect();
    let wide: String = (0..8).map(|i| (0..300).map(|c| format!("{}{i}", char::from_u32(0x4e00 + c).unwrap())).collect::<Vec<_>>().join(",") + "\n").collect();
    for (name, trie, kind, expected) in [("many-words", &many, "flag-words", "Too many words"), ("wide", &wide, "words", WORD)] {
        check(name, &[("cspell.json", json("./x.trie", kind).as_bytes()), ("x.trie", format!("{head}{trie}").as_bytes()), ("a.txt", b"wrold\n")], expected);
    }
    #[cfg(unix)]
    check("device", &[("cspell.json", json("/dev/zero", "words").as_bytes()), ("a.txt", b"wrold\n")], "not a regular file");
}

#[test]
fn nested_configuration() {
    let yaml = format!("words: {}{}\n", "[".repeat(50_000), "]".repeat(50_000));
    check("yaml", &[("cspell.yaml", yaml.as_bytes()), ("a.txt", b"wrold\n")], "Too many nested values");
    check("json", &[("cspell.json", "[".repeat(200_000).as_bytes()), ("a.txt", b"wrold\n")], "Failed to read config file");
}

#[test]
fn javascript_configuration() {
    let js = |name: &str, text: &str, expected: &str| check(name, &[("cspell.config.mjs", text.as_bytes()), ("a.txt", b"wrold\n")], expected);
    const REFUSED: &str = "--allow-js";
    js("js-loop", "let i = 0; while (true) i++; export default {};", REFUSED);
    js("js-recursion", "const f = (n) => f(n + 1) + 1; export default { words: [f(0)] };", REFUSED);
    js("js-memory", "let s = 'aaaaaaaaaaaaaaaa'; for (let i = 0; i < 64; i++) s += s; export default { words: [s] };", REFUSED);
    js("js-list", "let s = [1, 2, 3, 4]; for (let i = 0; i < 64; i++) s = [...s, ...s]; export default { words: s };", REFUSED);
    js("js-repeat", "export default { words: ['a'.repeat(1e12)] };", REFUSED);
    js("js-nested", &format!("export default {}1{};", "[".repeat(100_000), "]".repeat(100_000)), REFUSED);
    js("js-chain", &format!("export default a{};", ".b".repeat(200_000)), REFUSED);
    js("js-regex", "export default { words: ['a'.repeat(40).replace(/(a|aa)+$b/, '')] };", WORD);
    js("js-read", "import fs from 'node:fs'; export default { words: fs.readFileSync('/dev/zero', 'utf8') };", REFUSED);
    js("js-run", "import { execSync } from 'node:child_process'; execSync('touch ran'); export default {};", REFUSED);
    js("js-write", "import fs from 'node:fs'; fs.writeFileSync('ran', ''); export default {};", REFUSED);
    js("js-cycle", "const a = {}; a.a = a; export default { words: [], x: a };", REFUSED);
    js("js-unicode", "export default { words: ['\u{1F600}\u{0}'], x: `\\ud800` }; //\u{2028}", "a.txt:1:1");
}
