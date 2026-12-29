//! What cspell does not do: nothing of a project runs unless the user asks, and files are changed with care.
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
        let dir = std::env::temp_dir().join(format!("cspell-rs-own-{}-{name}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = Project(real(&dir));
        for (file, text) in files {
            let path = p.0.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        p
    }
    /// Exit code, standard output and standard error.
    fn run(&self, args: &str) -> (i32, String, String) {
        let args: Vec<&str> = args.split_whitespace().collect();
        let home = self.0.join("home");
        let mut command = Command::new(env!("CARGO_BIN_EXE_cspell-rs"));
        command.env("HOME", &home).env("USERPROFILE", &home).env("APPDATA", &home).env_remove("XDG_CONFIG_HOME");
        let out = command.args(args).env("COLUMNS", "200").current_dir(&self.0).output().unwrap();
        let text = |b: &[u8]| {
            let text = String::from_utf8_lossy(b).replace(self.0.to_str().unwrap(), "<DIR>");
            if cfg!(windows) { text.replace('\\', "/") } else { text }
        };
        (out.status.code().unwrap_or(-1), text(&out.stdout), text(&out.stderr))
    }
    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.0.join(file)).unwrap()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn programs_of_a_project_need_permission() {
    let write = "require('fs').writeFileSync('ran', '');";
    let reporter = format!("{write} exports.getReporter = () => ({{ issue: (i) => console.log('> ' + i.text) }});");
    let config = format!("{write} module.exports = {{ words: ['helo'] }};");
    let p = Project::new("programs", &[("r.cjs", &reporter), ("cspell.json", r#"{"reporters": ["./r.cjs"]}"#), ("js/cspell.config.cjs", &config), ("a.txt", "wrold helo\n"), ("js/a.txt", "wrold helo\n")]);
    let (code, out, err) = p.run("--no-progress a.txt");
    assert!(code == 1 && out.contains("(wrold)") && err.contains("Reporter \"./r.cjs\" is a program of the project") && err.contains("--allow-js"), "{out}{err}");
    assert!(p.run("--reporter ./r.cjs a.txt").2.contains("--allow-js"));
    let (code, _, err) = p.run("-c js/cspell.config.cjs a.txt");
    assert!(code == 1 && err.contains("--allow-js"), "{err}");
    assert!(!p.0.join("ran").exists());
    let (code, out, err) = p.run("--allow-js a.txt");
    assert_eq!((code, &*out, &*err), (1, "> wrold\n> helo\n", ""));
    assert!(p.0.join("ran").exists());
    let (_, out, err) = p.run("--allow-js --no-progress -c js/cspell.config.cjs a.txt");
    assert!(out.contains("wrold") && !out.contains("helo"), "{out}{err}");
}

#[test]
fn failing_reporters() {
    let p = Project::new("failing", &[
        ("throw.mjs", "export const getReporter = () => ({ issue() { throw new Error('boom'); } });"),
        ("exit.mjs", "export const getReporter = () => ({ begin: 1, progress() { process.exit(0); } });"),
        ("code.mjs", "export const getReporter = () => ({ result() { setTimeout(() => console.log('late'), 20); process.exitCode = 3; } });"),
        ("none.mjs", "export const x = 1;"),
        ("a.txt", "wrold\n"),
        ("b.txt", "world\n"),
    ]);
    for (args, message) in [("throw.mjs a.txt", "boom"), ("exit.mjs a.txt", "ended too early"), ("none.mjs a.txt", "Failed to load reporter")] {
        let (code, out, err) = p.run(&format!("--allow-js --reporter ./{args}"));
        assert!(code == 1 && err.contains(message), "{args}: {code}\n{out}{err}");
    }
    assert_eq!(p.run("--allow-js --reporter ./code.mjs b.txt"), (1, "late\n".into(), String::new()));
}

#[test]
fn plug_and_play() {
    let p = Project::new("pnp", &[]);
    let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pnp");
    fs::create_dir_all(p.0.join(".yarn/cache")).unwrap();
    for f in ["a.txt", "cspell.json", ".pnp.cjs", ".yarn/cache/c.zip"] {
        fs::copy(from.join(f), p.0.join(f)).unwrap();
    }
    assert_eq!(p.run("--no-progress --words-only a.txt").1, "globalwrd\nlinkedwrd\nbadwrd\n");
}

#[test]
fn init_keeps_the_rest_of_a_file() {
    let p = Project::new("init", &[("cspell.config.yaml", "# top\nwords: [a,  b] # mine\n\n\nlanguage: 'en'\n"), ("x.json", "{}")]);
    let (code, out, err) = p.run("init --locale fr --dictionary python --import ./x.json --no-comments");
    assert_eq!((code, &*out, &*err), (0, "", ""));
    assert_eq!(p.read("cspell.config.yaml"), "# top\nwords: [a,  b] # mine\n\n\nlanguage: fr\nimport:\n  - ./x.json\ndictionaries:\n  - python\n");
    // The same command again changes nothing.
    p.run("init --dictionary python --import ./x.json");
    assert_eq!(p.read("cspell.config.yaml").matches("python").count() + p.read("cspell.config.yaml").matches("x.json").count(), 2);
    let before = p.read("cspell.config.yaml");
    assert_eq!(p.run("init --import ./missing.json").0, 1);
    assert_eq!(p.read("cspell.config.yaml"), before);
}

#[test]
fn init_does_not_follow_links_out_of_the_project() {
    let p = Project::new("links", &[("out/secret.yaml", "words: [a]\n"), ("in/.git/HEAD", ""), ("home/x", "")]);
    #[cfg(unix)]
    std::os::unix::fs::symlink("../out/secret.yaml", p.0.join("in/cspell.yaml")).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(r"..\out\secret.yaml", p.0.join("in/cspell.yaml")).unwrap();
    let run = Command::new(env!("CARGO_BIN_EXE_cspell-rs")).args(["init", "--locale", "fr"]).current_dir(p.0.join("in")).output().unwrap();
    assert!(!run.status.success() && String::from_utf8_lossy(&run.stderr).contains("outside the project"));
    assert_eq!(p.read("out/secret.yaml"), "words: [a]\n");
}

#[test]
fn links() {
    let p = Project::new("link", &[("pkg/cspell-ext.json", r#"{"id": "me", "words": ["wrold"]}"#), ("pkg/package.json", r#"{"name": "@me/pkg"}"#), ("a.txt", "wrold\n")]);
    assert_eq!(p.run("a.txt").0, 1);
    assert_eq!(p.run("link add ./pkg/cspell-ext.json ./missing.json").0, 1);
    assert!(!p.run("link").1.contains("@me/pkg"));
    let (code, out, _) = p.run("link add ./pkg/cspell-ext.json");
    assert!(code == 0 && out.contains("<DIR>/pkg/cspell-ext.json"));
    assert!(p.run("link").1.contains("@me/pkg"));
    assert_eq!(p.run("a.txt").0, 0);
    assert_eq!(p.run("link remove @me/pkg"), (0, "Removing:\n<DIR>/pkg/cspell-ext.json\n".into(), String::new()));
    assert_eq!(p.run("a.txt").0, 1);
}
