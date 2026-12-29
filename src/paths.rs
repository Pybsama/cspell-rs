//! Paths as text. Inside of the program they have `/` on every system, as in `C:/a/b`; `show` writes them as the system does.
use std::borrow::Cow;
use std::path::{Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicBool, Ordering};

/// Whether paths may lead to other computers, see `allow_network`.
static NETWORK: AtomicBool = AtomicBool::new(false);

pub trait PathText {
    fn text(&self) -> Cow<'_, str>;
    fn show(&self) -> String;
}

impl PathText for Path {
    fn text(&self) -> Cow<'_, str> {
        match self.to_string_lossy() {
            t if cfg!(windows) => Cow::Owned(windows_text(&t)),
            t => t,
        }
    }

    fn show(&self) -> String {
        native(&self.text())
    }
}

fn has_drive(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() > 1 && b[0].is_ascii_alphabetic() && b[1] == b':' && b.get(2).is_none_or(|c| *c == b'/')
}

fn windows_text(text: &str) -> String {
    let text = match text.strip_prefix(r"\\?\") {
        Some(rest) => rest.strip_prefix(r"UNC\").map_or(rest.to_owned(), |r| format!(r"\\{r}")),
        None => text.to_owned(),
    };
    let mut out = text.replace('\\', "/");
    if has_drive(&out) {
        out[..1].make_ascii_uppercase();
    }
    out
}

/// Text of a path or glob from the user, with `/`.
pub fn slashes(text: &str) -> Cow<'_, str> {
    if cfg!(windows) { Cow::Owned(windows_text(text)) } else { Cow::Borrowed(text) }
}

/// Text of a path as the system writes it.
pub fn native(text: &str) -> String {
    if cfg!(windows) { text.replace('/', "\\") } else { text.to_owned() }
}

pub fn is_absolute(text: &str) -> bool {
    text.starts_with('/') || cfg!(windows) && (text.starts_with('\\') || has_drive(&windows_text(text)) && text.len() > 2)
}

/// Folder without the slash at the end, except for the top one.
pub fn bare(dir: &str) -> &str {
    let bare = dir.trim_end_matches('/');
    if bare.is_empty() || cfg!(windows) && bare.ends_with(':') { dir } else { bare }
}

/// Absolute path as it follows `file://`.
pub fn in_address(path: &str) -> String {
    match path.strip_prefix("//") {
        Some(host) if cfg!(windows) => host.to_owned(),
        _ if cfg!(windows) && has_drive(path) => format!("/{path}"),
        _ => path.to_owned(),
    }
}

/// Reverse of `in_address` for files of this computer.
pub fn from_address(path: &str) -> &str {
    path.strip_prefix('/').filter(|p| cfg!(windows) && has_drive(&windows_text(p))).unwrap_or(path)
}

/// Whether an error means that there is no such file. Windows has another one for names that cannot exist, such as `*.md`.
pub fn is_missing(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::{InvalidFilename, NotFound};
    e.kind() == NotFound || cfg!(windows) && e.kind() == InvalidFilename
}

pub fn cwd() -> std::io::Result<String> {
    Ok(std::env::current_dir()?.text().into_owned())
}

pub fn home() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// Real place of a file.
pub fn real(path: &Path) -> std::io::Result<PathBuf> {
    let real = path.canonicalize()?;
    Ok(if cfg!(windows) { real.text().into_owned().into() } else { real })
}

/// Windows shows who the user is to any computer in a path like `\\host\share`, so a project must not name one.
/// They work after the user has given one: as an argument, a folder of the editor, or the current folder.
pub fn allow_network(path: &str) {
    if cfg!(windows) && windows_text(path).starts_with("//") {
        NETWORK.store(true, Ordering::Relaxed);
    }
}

/// Start of a Windows path; `None` for one that is refused.
pub fn prefix(kind: Prefix, whole: &std::ffi::OsStr) -> Option<PathBuf> {
    match kind {
        Prefix::Disk(d) | Prefix::VerbatimDisk(d) => Some(format!("{}:", d.to_ascii_uppercase() as char).into()),
        Prefix::UNC(host, share) | Prefix::VerbatimUNC(host, share) if NETWORK.load(Ordering::Relaxed) => Some(format!(r"\\{}\{}", host.to_string_lossy(), share.to_string_lossy()).into()),
        _ => NETWORK.load(Ordering::Relaxed).then(|| whole.into()),
    }
}

/// The path, or the top folder if what is left of it still names another computer, as in `\??\UNC\host`.
pub fn local(path: PathBuf) -> PathBuf {
    if cfg!(windows) && !NETWORK.load(Ordering::Relaxed) && leaves(&path.to_string_lossy()) { "/".into() } else { path }
}

fn leaves(text: &str) -> bool {
    let text = windows_text(text);
    text.starts_with("//") || text.starts_with("/??")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_of_windows() {
        for (path, want) in [(r"c:\a\B", "C:/a/B"), (r"\\?\C:\a", "C:/a"), (r"\\?\UNC\h\s\a", "//h/s/a"), ("a/b", "a/b"), ("ab:c", "ab:c"), (r"d:\", "D:/")] {
            assert_eq!(windows_text(path), want);
        }
    }

    #[test]
    fn other_computers() {
        for path in [r"\\h\s\a", "//h/s", r"\/h/s", r"\\?\UNC\h\s", r"\??\UNC\h\s", "/??/UNC/h/s"] {
            assert!(leaves(path), "{path}");
        }
        for path in [r"C:\a", r"\\?\C:\a", "/a//b", "a/??/UNC", r"\a"] {
            assert!(!leaves(path), "{path}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths() {
        let normal = |p: &str| crate::glob::normalize(Path::new(p)).text().into_owned();
        assert_eq!(normal(r"c:\a\.\b\..\c"), "C:/a/c");
        assert_eq!(normal(r"\\?\C:\a/b"), "C:/a/b");
        // Another computer.
        assert_eq!(normal(r"\\host\share\a"), "/a");
        assert_eq!(normal("//host/share/a"), "/a");
        for path in [r"\\h\s\??\UNC\host\share\a", "//h/s/??/UNC/host/share/a", r"\\?\C:\//host/share/a", r"\\?\UNC\h\s\//host/share/a", r"\??\UNC\host\share\a", r"\\.\UNC\host\share\a", r"\\?\GLOBALROOT\??\UNC\host\share\a"] {
            for path in [PathBuf::from(path), Path::new(r"C:\p").join(path)] {
                let done = crate::glob::normalize(&path);
                assert!(!leaves(&done.to_string_lossy()), "{path:?}: {done:?}");
            }
        }
        assert_eq!((in_address("C:/a"), from_address("/C:/a"), from_address("/a")), ("/C:/a".into(), "C:/a", "/a"));
        assert!(is_absolute(r"C:\a") && is_absolute("c:/a") && !is_absolute("c:a") && !is_absolute("a/b"));
        assert_eq!((bare("C:/"), bare("C:/a/")), ("C:/", "C:/a"));
        assert_eq!(Path::new("C:/a").show(), r"C:\a");
    }
}
