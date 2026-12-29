//! Talks to `cspell-rs lsp` the way an editor does.
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

/// Real place of a folder, on Windows in the usual form.
fn real(dir: &Path) -> PathBuf {
    dir.canonicalize().unwrap().to_str().unwrap().trim_start_matches(r"\\?\").into()
}

struct Editor {
    child: Child,
    input: ChildStdin,
    messages: Receiver<Value>,
    /// Messages that arrived while waiting for something else.
    later: Vec<Value>,
    root: PathBuf,
    id: u64,
}

impl Editor {
    fn new(name: &str, files: &[(&str, &str)]) -> Editor {
        let root = std::env::temp_dir().join(format!("cspell-rs-lsp {name} {}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = real(&root);
        for (path, text) in files {
            fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            fs::write(root.join(path), text).unwrap();
        }
        let mut child = Command::new(env!("CARGO_BIN_EXE_cspell-rs")).arg("lsp").current_dir(std::env::temp_dir()).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let (tx, messages) = channel();
        std::thread::spawn(move || {
            loop {
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if out.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    if line == "\r\n" {
                        break;
                    }
                    length = line.trim().strip_prefix("Content-Length: ").unwrap().parse().unwrap();
                }
                let mut body = vec![0; length];
                out.read_exact(&mut body).unwrap();
                if tx.send(serde_json::from_slice(&body).unwrap()).is_err() {
                    return;
                }
            }
        });
        let input = child.stdin.take().unwrap();
        let mut e = Editor { child, input, messages, later: vec![], root, id: 0 };
        let caps = json!({ "workspace": { "didChangeWatchedFiles": { "dynamicRegistration": true, "relativePatternSupport": true } } });
        let r = e.request("initialize", json!({ "processId": null, "capabilities": caps, "workspaceFolders": [{ "uri": e.uri(""), "name": name }] }));
        assert_eq!(r["result"]["capabilities"]["textDocumentSync"]["change"], 2);
        e.notify("initialized", json!({}));
        e
    }

    fn uri(&self, path: &str) -> String {
        let mut path = self.root.join(path).to_str().unwrap().replace(' ', "%20");
        if cfg!(windows) {
            // As VS Code writes it.
            path = format!("/{}%3A{}", path[..1].to_lowercase(), path[2..].replace('\\', "/"));
        }
        format!("file://{path}").trim_end_matches('/').to_owned()
    }

    fn write(&mut self, message: &Value) {
        let body = message.to_string();
        write!(self.input, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        self.input.flush().unwrap();
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.write(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn wait(&mut self, wanted: impl Fn(&Value) -> bool) -> Value {
        if let Some(i) = self.later.iter().position(&wanted) {
            return self.later.remove(i);
        }
        loop {
            let m = self.messages.recv_timeout(Duration::from_secs(20)).expect("no answer");
            if wanted(&m) {
                return m;
            }
            self.later.push(m);
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        let id = self.id;
        self.write(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        self.wait(|m| m["id"] == id && m["method"].is_null())
    }

    fn open(&mut self, uri: &str, language: &str, text: &str) {
        self.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri, "languageId": language, "version": 1, "text": text } }));
    }

    fn change(&mut self, uri: &str, version: u64, changes: Value) {
        self.notify("textDocument/didChange", json!({ "textDocument": { "uri": uri, "version": version }, "contentChanges": changes }));
    }

    /// `line:character word` of the next report for a text.
    fn problems(&mut self, uri: &str) -> Vec<String> {
        let m = self.wait(|m| m["method"] == "textDocument/publishDiagnostics" && m["params"]["uri"] == uri);
        let list = m["params"]["diagnostics"].as_array().unwrap();
        list.iter()
            .map(|d| {
                let word = d["message"].as_str().unwrap().split(['(', ')']).nth(1).unwrap().to_owned();
                let (a, b) = (&d["range"]["start"], &d["range"]["end"]);
                // Letters can be written with more characters, such as `\'e`.
                assert!(b["character"].as_u64().unwrap() - a["character"].as_u64().unwrap() >= word.encode_utf16().count() as u64);
                format!("{}:{} {word}", a["line"], a["character"])
            })
            .collect()
    }

    fn actions(&mut self, uri: &str, line: u64, character: u64) -> Vec<Value> {
        let at = json!({ "line": line, "character": character });
        let r = self.request("textDocument/codeAction", json!({ "textDocument": { "uri": uri }, "range": { "start": at, "end": at }, "context": { "diagnostics": [] } }));
        r["result"].as_array().unwrap().clone()
    }

    /// Runs the action with this title.
    fn run(&mut self, actions: &[Value], title: &str) -> Value {
        let a = actions.iter().find(|a| a["title"] == title).unwrap_or_else(|| panic!("{title} not in {actions:?}"));
        self.request("workspace/executeCommand", json!({ "command": a["command"]["command"], "arguments": a["command"]["arguments"] }))
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.root.join(path)).unwrap()
    }

    fn close(mut self) {
        assert_eq!(self.request("shutdown", Value::Null)["result"], Value::Null);
        self.notify("exit", Value::Null);
        assert!(self.child.wait().unwrap().success());
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

fn titles(actions: &[Value]) -> Vec<&str> {
    actions.iter().map(|a| a["title"].as_str().unwrap()).collect()
}

#[test]
fn typing_and_fixing() {
    let mut e = Editor::new("typing", &[]);
    let uri = e.uri("note.md");
    e.open(&uri, "markdown", "😀 A recieve box\r\nand a blurgg.\n");
    assert_eq!(e.problems(&uri), ["0:5 recieve", "1:6 blurgg"]);

    let found = e.actions(&uri, 0, 7);
    let names = titles(&found);
    assert_eq!(names[0], "Change to \"receive\"");
    assert!(names.contains(&"Change to \"relieve\"") && names.contains(&"Add \"recieve\" to cspell.json"), "{names:?}");
    assert_eq!(found[0]["isPreferred"], true);
    let edit = &found[0]["edit"]["changes"][&uri][0];
    assert_eq!(edit["range"], json!({ "start": { "line": 0, "character": 5 }, "end": { "line": 0, "character": 12 } }));

    // Several edits in one message, each on the result of the one before.
    e.change(&uri, 2, json!([edit_of(edit), { "range": { "start": { "line": 1, "character": 5 }, "end": { "line": 1, "character": 5 } }, "text": " wwrong" }]));
    assert_eq!(e.problems(&uri), ["1:6 wwrong", "1:13 blurgg"]);
    e.change(&uri, 3, json!([{ "text": "all good" }]));
    assert_eq!(e.problems(&uri), [""; 0]);
    assert!(e.actions(&uri, 0, 1).is_empty());

    e.notify("textDocument/didClose", json!({ "textDocument": { "uri": uri } }));
    assert_eq!(e.problems(&uri), [""; 0]);
    e.close();
}

fn edit_of(e: &Value) -> Value {
    json!({ "range": e["range"], "text": e["newText"] })
}

#[test]
fn adding_words() {
    let config = "{\n  // Project words\n  \"words\": [\n    \"alphaz\"\n  ]\n}\n";
    let mut e = Editor::new("adding", &[("cspell.json", config), ("sub/cspell.yaml", "language: en\nflagWords: [xyzzyq]\n")]);
    let (a, b) = (e.uri("a.txt"), e.uri("sub/b.txt"));
    e.open(&a, "plaintext", "alphaz blurgg recieve");
    e.open(&b, "plaintext", "blurgg");
    assert_eq!(e.problems(&a), ["0:7 blurgg", "0:14 recieve"]);
    // Settings of the root also apply in the folder below, as in cspell.
    assert_eq!(e.problems(&b), ["0:0 blurgg"]);

    let found = e.actions(&a, 0, 8);
    assert!(e.run(&found, "Add \"blurgg\" to cspell.json")["error"].is_null());
    assert_eq!(e.read("cspell.json"), "{\n  // Project words\n  \"words\": [\n    \"alphaz\",\n    \"blurgg\"\n  ]\n}\n");
    assert_eq!(e.problems(&a), ["0:14 recieve"]);
    assert_eq!(e.problems(&b), [""; 0]);

    e.change(&b, 2, json!([{ "text": "xyzzyq" }]));
    assert_eq!(e.problems(&b), ["0:0 xyzzyq"]);
    let found = e.actions(&b, 0, 0);
    e.run(&found, "Ignore \"xyzzyq\" in cspell.yaml");
    assert_eq!(e.read("sub/cspell.yaml"), "language: en\nflagWords: [xyzzyq]\nignoreWords:\n  - xyzzyq\n");
    assert_eq!(e.problems(&b), [""; 0]);
    e.close();
}

#[test]
fn unsaved_configuration_is_kept() {
    let mut e = Editor::new("unsaved", &[("cspell.json", "{}")]);
    let (a, c) = (e.uri("a.txt"), e.uri("cspell.json"));
    e.open(&a, "plaintext", "blurgg");
    e.open(&c, "json", "{}");
    e.change(&c, 2, json!([{ "text": "{\"language\": \"en\"}" }]));
    assert_eq!(e.problems(&a).len(), 1);
    let found = e.actions(&a, 0, 0);
    e.run(&found, "Add \"blurgg\" to cspell.json");
    let m = e.wait(|m| m["method"] == "workspace/applyEdit");
    assert_eq!(m["params"]["edit"]["changes"][&c][0]["newText"], "{\"language\": \"en\", \"words\": [\"blurgg\"]}");
    assert_eq!(e.read("cspell.json"), "{}");
    e.close();
}

#[test]
fn dictionaries_and_watching() {
    let config = "{\"dictionaryDefinitions\": [{\"name\": \"own\", \"path\": \"./words/own.txt\", \"addWords\": true}], \"dictionaries\": [\"own\"]}";
    let mut e = Editor::new("watching", &[("cspell.json", config), ("words/own.txt", "blurgg\n")]);
    let a = e.uri("a.txt");
    e.open(&a, "plaintext", "blurgg xyzzyq");
    assert_eq!(e.problems(&a), ["0:7 xyzzyq"]);
    let own = e.uri("words");
    e.wait(|m| m["method"] == "client/registerCapability" && m["params"].to_string().contains(&format!("{{\"baseUri\":\"{own}\",\"pattern\":\"own.txt\"}}")));

    let found = e.actions(&a, 0, 7);
    assert!(titles(&found).ends_with(&["Add \"xyzzyq\" to own.txt", "Add \"xyzzyq\" to cspell.json"]));
    e.run(&found, "Add \"xyzzyq\" to own.txt");
    assert_eq!(e.read("words/own.txt"), "blurgg\nxyzzyq\n");
    assert_eq!(e.problems(&a), [""; 0]);

    // The configuration breaks, then works again.
    let changed = json!({ "changes": [{ "uri": e.uri("cspell.json"), "type": 2 }] });
    fs::write(e.root.join("cspell.json"), "{ \"words\": [").unwrap();
    e.notify("workspace/didChangeWatchedFiles", changed.clone());
    assert_eq!(e.problems(&a), [""; 0]);
    let m = e.wait(|m| m["method"] == "window/showMessage");
    assert!(m["params"]["message"].as_str().unwrap().contains("Failed to read config file"));
    fs::write(e.root.join("cspell.json"), "{}").unwrap();
    e.notify("workspace/didChangeWatchedFiles", changed);
    assert_eq!(e.problems(&a), ["0:0 blurgg", "0:7 xyzzyq"]);
    e.close();
}

#[test]
fn selection_of_files() {
    let config = "{\"files\": [\"src/**\"], \"ignorePaths\": [\"*.gen.ts\"], \"useGitignore\": true}";
    let mut e = Editor::new("selection", &[("cspell.json", config), (".gitignore", "out\n"), ("other/cspell.json", "{\"words\": [\"blurgg\"]}")]);
    let text = "blurgg";
    for (path, count) in [("src/a.ts", 1), ("a.ts", 0), ("src/a.gen.ts", 0), ("src/out/a.ts", 0), ("src/a.png", 0)] {
        let uri = e.uri(path);
        e.open(&uri, "typescript", text);
        assert_eq!(e.problems(&uri).len(), count, "{path}");
    }
    // Texts without a file use the language of the editor.
    e.open("untitled:Untitled-1", "typescript", "blurgg printf unshift");
    assert_eq!(e.problems("untitled:Untitled-1"), ["0:0 blurgg"]);
    // Outside of the workspace, the folder of the file decides.
    let other = e.uri("other");
    e.notify("workspace/didChangeWorkspaceFolders", json!({ "event": { "removed": [{ "uri": e.uri(""), "name": "" }], "added": [] } }));
    e.open(&format!("{other}/x.txt"), "plaintext", text);
    assert_eq!(e.problems(&format!("{other}/x.txt")), [""; 0]);
    e.close();
}

#[test]
fn bad_messages() {
    let mut e = Editor::new("bad", &[]);
    let uri = e.uri("a.txt");
    e.input.write_all(b"Content-Length: 5\r\n\r\n{\"a\":").unwrap();
    assert_eq!(e.wait(|m| m["error"]["code"] == -32700)["id"], Value::Null);
    assert_eq!(e.request("textDocument/unknown", json!({}))["error"]["code"], -32601);
    assert_eq!(e.request("textDocument/codeAction", Value::Null)["result"], json!([]));
    assert!(e.request("workspace/executeCommand", json!({ "command": "cspell-rs.addWord" }))["error"]["code"].is_i64());
    e.change(&uri, 1, json!([{ "text": "blurgg" }]));
    e.notify("textDocument/didOpen", Value::Null);
    e.open(&uri, "plaintext", "é");
    assert_eq!(e.problems(&uri), [""; 0]);
    let far = json!({ "start": { "line": 7, "character": 9 }, "end": { "line": 2, "character": 0 } });
    e.change(&uri, 2, json!([{ "range": far, "text": " blurgg" }]));
    assert_eq!(e.problems(&uri), ["0:2 blurgg"]);
    e.close();
}

/// The editor shows what the command line prints.
#[test]
fn same_as_command_line() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut compared = 0;
    for folder in fs::read_dir(&fixtures).unwrap().map(|f| f.unwrap().path()).filter(|p| p.is_dir()) {
        let files: Vec<(String, Vec<u8>)> = fs::read_dir(&folder)
            .unwrap()
            .map(|f| f.unwrap())
            .filter(|f| f.path().is_file())
            .map(|f| (f.file_name().into_string().unwrap(), fs::read(f.path()).unwrap()))
            .collect();
        let mut e = Editor::new(&format!("cli {}", folder.file_name().unwrap().to_str().unwrap()), &[]);
        copy(&folder, &e.root);
        for (name, bytes) in files {
            let Ok(text) = String::from_utf8(bytes) else { continue };
            if text.starts_with('\u{feff}') {
                continue;
            }
            let out = Command::new(env!("CARGO_BIN_EXE_cspell-rs")).args(["--no-color", "--no-progress", "--no-summary", "--reporter", "default", "--file", &name]).current_dir(&e.root).output().unwrap();
            let line = |l: &str| {
                let rest = l.strip_prefix(&format!("{name}:"))?;
                let (place, rest) = rest.split_once(" - ")?;
                let (row, col) = place.split_once(':')?;
                let word = rest.split_once('(')?.1.split(')').next()?;
                Some(format!("{}:{} {word}", row.parse::<usize>().ok()? - 1, col.parse::<usize>().ok()? - 1))
            };
            let wanted: Vec<String> = String::from_utf8_lossy(&out.stdout).lines().filter_map(line).collect();
            let uri = e.uri(&name);
            e.open(&uri, "plaintext", &text);
            assert_eq!(e.problems(&uri), wanted, "{} {name}", folder.display());
            compared += wanted.len();
        }
        e.close();
    }
    assert!(compared > 100, "{compared}");
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap().map(Result::unwrap) {
        let name = e.file_name().to_string_lossy().replace("_gitignore", ".gitignore");
        if e.path().is_dir() { copy(&e.path(), &to.join(name)) } else { fs::copy(e.path(), to.join(name)).map(drop).unwrap() }
    }
}
