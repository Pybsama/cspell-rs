//! Compares the program with recorded output of the real cspell, one entry per line of `cases.txt`.
//! `{}` in a case starts the program again.
//! `CSPELL=<path to cspell/bin.mjs> cargo test --test compat` records the output again.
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

fn expected_file(tests: &Path, case: &str) -> PathBuf {
    let name: String = case.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    tests.join("expected").join(format!("{name}.txt"))
}

#[test]
#[cfg(unix)]
fn same_output_as_cspell() {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let dir = std::env::temp_dir().join(format!("cspell-rs-test-{}", std::process::id()));
    copy(&tests.join("fixtures"), &dir);
    let dir = dir.canonicalize().unwrap();
    // Things that cannot be stored in a repository.
    for repo in ["git", "git/nested"] {
        fs::create_dir_all(dir.join(repo).join(".git")).unwrap();
    }
    std::os::unix::fs::symlink("link_target", dir.join("git/linkdir")).unwrap();
    std::os::unix::fs::symlink("src/ok.txt", dir.join("git/linkfile.txt")).unwrap();

    let real = std::env::var("CSPELL").ok();
    if let Some(modules) = real.as_ref().and_then(|p| Path::new(p).parent()?.parent()) {
        std::os::unix::fs::symlink(modules, dir.join("node_modules")).unwrap();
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
        let out = Command::new("sh").arg("-c").arg(shell).env("COLUMNS", "120").env("HOME", dir.join("home")).current_dir(dir.join(folder)).output().unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).replace(dir.to_str().unwrap(), "<DIR>");
        let err: Vec<String> = text(&out.stderr).lines().map(hide_time).collect();
        format!("{}--- exit code {}\n{}\n", hide_perf(&text(&out.stdout)), out.status.code().unwrap_or(-1), err.join("\n"))
    };
    let check = |case: &str| {
        let (file, found) = (expected_file(&tests, case), run(case));
        if real.is_some() {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, found).unwrap();
            return None;
        }
        let expected = fs::read_to_string(&file).unwrap_or_default();
        (found != expected).then(|| format!("== {case}\n-- expected\n{expected}-- found\n{found}"))
    };
    let list: Vec<&str> = cases.lines().filter(|l| !l.is_empty()).collect();
    let failed: Vec<String> = list.par_iter().filter_map(|c| check(c)).collect();
    fs::remove_dir_all(&dir).unwrap();
    assert!(failed.is_empty(), "{} cases differ\n{}", failed.len(), failed.join("\n"));
}
