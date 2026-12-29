//! Files inside zip archives and packages of Yarn Plug'n'Play. The `.pnp.cjs` file is only read, never run.
use crate::config::{MAX_UNPACKED, read_plain};
use crate::glob::normalize;
use serde_json::Value;
use std::io::{Error, ErrorKind, Read, Result, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Archive and name of a path like `/a/b.zip/node_modules/c/d.txt`.
fn in_zip(path: &Path) -> Option<(PathBuf, String)> {
    let path = &normalize(path);
    path.ancestors().skip(1).filter(|a| a.extension().is_some_and(|e| e == "zip") && a.is_file()).find_map(|a| {
        Some((a.to_owned(), path.strip_prefix(a).ok()?.to_str()?.replace('\\', "/")))
    })
}

fn bad() -> Error {
    Error::new(ErrorKind::InvalidData, "damaged zip archive")
}

fn number(data: &[u8], at: usize, len: usize) -> Result<usize> {
    let bytes = data.get(at..at + len).ok_or_else(bad)?;
    Ok(bytes.iter().rev().fold(0, |n, b| n << 8 | *b as usize))
}

/// Start, size and method of a file in an archive.
fn entry(file: &mut std::fs::File, name: &str) -> Result<(u64, usize, usize)> {
    let size = file.metadata()?.len();
    let tail = size.min(66_000);
    file.seek(SeekFrom::Start(size - tail))?;
    let mut end = vec![];
    file.take(tail).read_to_end(&mut end)?;
    let at = end.windows(4).rposition(|w| w == b"PK\x05\x06").ok_or_else(bad)?;
    let (len, start) = (number(&end, at + 12, 4)?, number(&end, at + 16, 4)?);
    if len as u64 > size {
        return Err(bad());
    }
    file.seek(SeekFrom::Start(start as u64))?;
    let mut list = vec![0; len];
    file.read_exact(&mut list)?;
    let mut at = 0;
    while list.get(at..at + 4) == Some(b"PK\x01\x02") {
        let long = number(&list, at + 28, 2)?;
        if list.get(at + 46..at + 46 + long) == Some(name.as_bytes()) {
            return Ok((number(&list, at + 42, 4)? as u64, number(&list, at + 20, 4)?, number(&list, at + 10, 2)?));
        }
        at += 46 + long + number(&list, at + 30, 2)? + number(&list, at + 32, 2)?;
    }
    Err(ErrorKind::NotFound.into())
}

fn read_entry(archive: &Path, name: &str) -> Result<Vec<u8>> {
    let mut file = std::fs::File::open(archive)?;
    let (start, size, method) = entry(&mut file, name)?;
    let mut head = [0; 30];
    file.seek(SeekFrom::Start(start))?;
    file.read_exact(&mut head)?;
    file.seek_relative((number(&head, 26, 2)? + number(&head, 28, 2)?) as i64)?;
    let data = file.take(size as u64);
    let mut out = vec![];
    match method {
        0 => data.take(MAX_UNPACKED + 1).read_to_end(&mut out)?,
        8 => flate2::read::DeflateDecoder::new(data).take(MAX_UNPACKED + 1).read_to_end(&mut out)?,
        _ => return Err(Error::other("unknown compression in a zip archive")),
    };
    if out.len() as u64 > MAX_UNPACKED {
        return Err(Error::other("the unpacked data is too large"));
    }
    Ok(out)
}

/// Content of a file in an archive; `None` for other paths.
pub fn read(path: &Path) -> Option<Result<Vec<u8>>> {
    in_zip(path).map(|(archive, name)| read_entry(&archive, &name))
}

pub fn is_file(path: &Path) -> bool {
    path.is_file() || in_zip(path).is_some_and(|(archive, name)| std::fs::File::open(archive).and_then(|mut f| entry(&mut f, &name)).is_ok())
}

/// Packages of a project, from `.pnp.data.json` or the data in `.pnp.cjs`.
pub struct Packages {
    dir: PathBuf,
    /// Name, reference, folder and dependencies.
    list: Vec<(Option<String>, Option<String>, PathBuf, Value)>,
}

/// `/a/__virtual__/hash/1/b` is the same as `/b`.
fn real(path: PathBuf) -> PathBuf {
    let parts: Vec<_> = path.components().collect();
    let Some(at) = parts.iter().position(|p| matches!(p.as_os_str().to_str(), Some("__virtual__" | "$$virtual"))) else { return path };
    let up = parts.get(at + 2).and_then(|p| p.as_os_str().to_str()?.parse::<usize>().ok()).unwrap_or(0);
    parts[..at.saturating_sub(up)].iter().chain(parts.iter().skip(at + 3)).collect()
}

impl Packages {
    /// Looks upward from `from` for one of the files.
    pub fn find(from: &Path, names: &[String]) -> Option<Packages> {
        let file = from.ancestors().find_map(|d| names.iter().map(|n| d.join(n)).find(|f| f.is_file()))?;
        let dir = file.parent()?.to_owned();
        let data: Value = match read_plain(&dir.join(".pnp.data.json")) {
            Ok(text) => serde_json::from_str(&text).ok()?,
            Err(_) => {
                let text = read_plain(&file).ok()?;
                let start = text.find("RAW_RUNTIME_STATE")?;
                let start = start + text[start..].find('\'')? + 1;
                let mut json = String::new();
                let mut c = text[start..].chars();
                loop {
                    match c.next()? {
                        '\'' => break,
                        '\\' => json.extend(c.next().filter(|c| *c != '\n')),
                        c => json.push(c),
                    }
                }
                serde_json::from_str(&json).ok()?
            }
        };
        let text = |v: &Value| v.as_str().map(str::to_owned);
        let mut list = vec![];
        for package in data["packageRegistryData"].as_array()? {
            for store in package[1].as_array().into_iter().flatten() {
                let Some(place) = store[1]["packageLocation"].as_str() else { continue };
                list.push((text(&package[0]), text(&store[0]), normalize(&dir.join(place)), store[1]["packageDependencies"].clone()));
            }
        }
        Some(Packages { dir, list })
    }

    /// Folder of a package that `from` depends on.
    pub fn resolve(&self, name: &str, from: &Path) -> Option<PathBuf> {
        let owner = self.list.iter().filter(|p| from.starts_with(&p.2) || from.starts_with(real(p.2.clone()))).max_by_key(|p| p.2.as_os_str().len());
        let top = self.list.iter().find(|p| p.2 == self.dir);
        [owner, top].into_iter().flatten().find_map(|p| {
            let wanted = p.3.as_array()?.iter().find(|d| d[0] == name)?;
            let (name, reference) = match &wanted[1] {
                Value::Array(a) => (a.first()?.as_str()?, a.get(1)?.as_str()?),
                v => (name, v.as_str()?),
            };
            let found = self.list.iter().find(|p| p.0.as_deref() == Some(name) && p.1.as_deref() == Some(reference))?;
            Some(real(found.2.clone()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_paths() {
        assert_eq!(real("/a/.yarn/__virtual__/x-1/0/cache/b.zip/c".into()), Path::new("/a/.yarn/cache/b.zip/c"));
        assert_eq!(real("/a/.yarn/__virtual__/x-1/1/cache/b.zip/c".into()), Path::new("/a/cache/b.zip/c"));
        assert_eq!(real("/a/b".into()), Path::new("/a/b"));
    }
}
