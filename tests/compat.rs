//! Compares the program with recorded output of the real cspell, one entry per line of `cases.txt`.
//! `{}` in a case starts the program again.
//! `CSPELL=<path to cspell/bin.mjs> cargo test --test compat` records the output again; `npm ci` in `tests/cspell` installs that version.
//! `expected-windows` holds the output that is different on Windows.
use rayon::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap().map(Result::unwrap) {
        let name = e.file_name().to_string_lossy().replace("_gitignore", ".gitignore");
        if e.file_type().unwrap().is_dir() {
            copy(&e.path(), &to.join(name));
        } else {
            fs::copy(e.path(), to.join(name)).unwrap();
        }
    }
}

/// Replaces the time in progress lines, such as `1/9 a.md 12.34ms X`, and in reports.
fn hide_time(line: &str) -> String {
    if let Some((start, _)) = line.split_once("\"elapsedTimeMs\": ") {
        return format!("{start}\"elapsedTimeMs\": T,");
    }
    let is_time = |w: &str| ["\x1b[37m", "\x1b[33m", "\x1b[91m"].iter().fold(w, |w, c| w.trim_start_matches(c)).split_once("ms").is_some_and(|(n, _)| n.parse::<f64>().is_ok());
    line.split(' ').map(|w| if is_time(w) { "T" } else { w }).collect::<Vec<_>>().join(" ")
}

/// Leaves out the measurements inside of cspell.
fn hide_perf(text: &str) -> String {
    let mut inside = false;
    let keep = |l: &&str| {
        let was = inside || l.trim_start().starts_with("\"perf\": {");
        inside = was && l.trim_end() != "            },";
        !was
    };
    text.split('\n').filter(keep).map(hide_time).collect::<Vec<_>>().join("\n")
}

#[cfg(unix)]
use std::os::unix::fs::{symlink as link_file, symlink as link_folder};
#[cfg(windows)]
use std::os::windows::fs::{symlink_dir as link_folder, symlink_file as link_file};

/// Hides the test folder in all the ways to write it.
fn hide_folder(text: &str, dir: &str) -> String {
    let slashes = dir.replace('\\', "/");
    let mut text = text.to_owned();
    for name in [dir.replace('\\', "\\\\"), dir.to_owned(), format!("/{slashes}"), slashes] {
        text = text.replace(&name, "<DIR>");
        // Some addresses have the drive in lower case.
        if cfg!(windows) {
            let at = name.find(':').unwrap() - 1;
            text = text.replace(&[&name[..at], &name[at..].chars().next().unwrap().to_lowercase().to_string(), &name[at + 1..]].concat(), "<DIR>");
        }
    }
    text
}

fn expected_file(tests: &Path, case: &str) -> PathBuf {
    let name: String = case.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    tests.join("expected").join(format!("{name}.txt"))
}

#[test]
fn same_output_as_cspell() {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let dir = std::env::temp_dir().join(format!("cspell-rs-test-{}", std::process::id()));
    copy(&tests.join("fixtures"), &dir);
    let dir = dir.canonicalize().unwrap();
    let dir = PathBuf::from(dir.to_str().unwrap().trim_start_matches(r"\\?\"));
    // Things that cannot be stored in a repository.
    for repo in ["git", "git/nested"] {
        fs::create_dir_all(dir.join(repo).join(".git")).unwrap();
    }
    link_folder("link_target", dir.join("git/linkdir")).unwrap();
    link_file(if cfg!(windows) { r"src\ok.txt" } else { "src/ok.txt" }, dir.join("git/linkfile.txt")).unwrap();

    let real = std::env::var("CSPELL").ok();
    if let Some(modules) = real.as_ref().and_then(|p| Path::new(p).parent()?.parent()) {
        link_folder(modules, dir.join("node_modules")).unwrap();
    }
    let program = real.as_ref().map_or(format!("'{}'", env!("CARGO_BIN_EXE_cspell-rs")), |p| format!("node '{p}'"));
    let cases = fs::read_to_string(tests.join("cases.txt")).unwrap();
    let run = |case: &str| {
        let (folder, args) = case.split_once('|').unwrap();
        // A command comes first, then its options; only cspell runs JavaScript without being asked.
        let (command, args) = args.strip_prefix('$').map_or(("", args), |a| a.split_once(' ').unwrap_or((a, "")));
        let program = format!("{program} {command}");
        let color = if command.is_empty() { "--no-color" } else { "" };
        let args = if real.is_some() { args.replace(" --allow-js", "") } else { args.to_owned() };
        let shell = format!("{program} {color} {}", args.replace("{}", &format!("{program} {color}")));
        let folder = dir.join(folder);
        let shell = shell.replace("$PWD", &folder.to_str().unwrap().replace('\\', "/"));
        let home = dir.join("home");
        let mut sh = Command::new("sh");
        // The shell of Git for Windows would change arguments that look like paths.
        sh.arg("-c").arg(shell).env("COLUMNS", "120").env("HOME", &home).env("USERPROFILE", &home).env("MSYS_NO_PATHCONV", "1").current_dir(folder);
        let out = sh.output().unwrap();
        let text = |b: &[u8]| hide_folder(&String::from_utf8_lossy(b), dir.to_str().unwrap());
        let err: Vec<String> = text(&out.stderr).lines().map(hide_time).collect();
        format!("{}--- exit code {}\n{}\n", hide_perf(&text(&out.stdout)), out.status.code().unwrap_or(-1), err.join("\n"))
    };
    let check = |case: &str| {
        let (usual, found) = (expected_file(&tests, case), run(case));
        let windows = tests.join("expected-windows").join(usual.file_name().unwrap());
        let mut expected = fs::read_to_string(&usual).unwrap_or_default();
        if real.is_some() {
            if !cfg!(windows) {
                fs::write(usual, found).unwrap();
            } else if found != expected {
                fs::create_dir_all(windows.parent().unwrap()).unwrap();
                fs::write(windows, found).unwrap();
            } else {
                fs::remove_file(windows).ok();
            }
            return None;
        }
        if cfg!(windows) {
            expected = fs::read_to_string(windows).unwrap_or(expected);
        }
        (found != expected).then(|| format!("== {case}\n-- expected\n{expected}-- found\n{found}"))
    };
    let list: Vec<&str> = cases.lines().filter(|l| !l.is_empty()).collect();
    let failed: Vec<String> = list.par_iter().filter_map(|c| check(c)).collect();
    fs::remove_dir_all(&dir).unwrap();
    assert!(failed.is_empty(), "{} cases differ\n{}", failed.len(), failed.join("\n"));
}
