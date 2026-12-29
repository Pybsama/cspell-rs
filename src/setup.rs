//! The commands that write configuration: `init` and `link`.
use crate::cli::{Init, Link, LinkAction};
use crate::config::{Loader, global_file, global_places, is_script, parse_text, read_text, search_places};
use crate::edit::{Change, change, remove_comments, set_yaml_schema};
use crate::glob::relative;
use crate::report::inside;
use crate::settings::resolve_path;
use crate::term::{self, Cell, Paint, table};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const SCHEMA: &str = "https://raw.githubusercontent.com/streetsidesoftware/cspell/main/cspell.schema.json";

fn has_ext(path: &Path, list: &[&str]) -> bool {
    path.extension().is_some_and(|e| list.iter().any(|l| e == *l))
}

/// Configuration file of the current folder; other folders do not count.
fn existing(cwd: &Path) -> Option<PathBuf> {
    let has_section = |p: &Path| read_text(p).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).is_some_and(|v| v["cspell"].is_object());
    search_places().iter().map(|n| cwd.join(n)).find(|p| p.is_file() && (!p.ends_with("package.json") || has_section(p)))
}

fn new_file(cli: &Init, cwd: &Path) -> PathBuf {
    let name = match cli.format.as_deref() {
        Some("json") => "cspell.json",
        Some("jsonc") => "cspell.jsonc",
        Some("yml") => "cspell.config.yml",
        _ => "cspell.config.yaml",
    };
    let Some(output) = &cli.output else { return cwd.join(name) };
    let path = resolve_path(output, cwd);
    if has_ext(&path, &["json", "jsonc", "yaml", "yml"]) { path } else { path.join(name) }
}

/// Imports as they are written in the configuration file.
fn imports(names: &[String], file: &Path, cwd: &Path) -> Result<Vec<String>> {
    let dir = format!("{}/", file.parent().unwrap_or(Path::new("/")).to_string_lossy().trim_end_matches('/'));
    let loader = Loader::new(None, &cwd.to_string_lossy());
    let resolve = |name: &String| {
        let path = resolve_path(name, cwd);
        if path.is_file() {
            let near = relative(&dir, &path.to_string_lossy());
            return Ok(if near.starts_with("../") { near } else { format!("./{near}") });
        }
        if loader.has_package(name, file) {
            return Ok(name.clone());
        }
        bail!("Cannot resolve import: {name}")
    };
    names.iter().map(resolve).collect()
}

/// Creates a configuration file or changes the one that is there. The rest of its text stays as it is.
pub fn init(cli: Init) -> Result<ExitCode> {
    let cwd = std::env::current_dir()?;
    let named = cli.config.is_some() || cli.output.is_some() || cli.format.is_some();
    let mut file = if named { None } else { existing(&cwd) };
    let mut import = cli.import.clone();
    // A script cannot be changed, so a new file imports it.
    let script = file.take_if(|f| is_script(f));
    if let Some(script) = &script {
        if cli.locale.is_none() && !cli.schema && import.is_empty() && cli.dictionary.is_empty() {
            return Ok(ExitCode::SUCCESS);
        }
        import.insert(0, format!("./{}", relative(&format!("{}/", cwd.display()), &script.to_string_lossy())));
    }
    let file = match (file, &cli.config) {
        (Some(file), _) => file,
        (None, Some(config)) => resolve_path(config, &cwd),
        (None, None) => new_file(&cli, &cwd),
    };
    if !named {
        // The name comes from the project, so a link must not lead somewhere else.
        inside(&file, &cwd).with_context(|| format!("Not changed: {}", file.display()))?;
    }
    let yaml = has_ext(&file, &["yaml", "yml"]);
    let is_new = !file.exists();
    let mut text = if !is_new { read_text(&file)? } else if yaml || has_ext(&file, &["toml"]) { String::new() } else { "{}\n".into() };
    let settings = if is_script(&file) { bail!("{} is a program, so it cannot be changed", file.display()) } else { parse_text(&file, &text).with_context(|| format!("Unable to parse {}", file.display()))? };
    let has_settings = script.is_some() || settings.as_object().is_some_and(|s| !s.is_empty());
    let comments = cli.comments || !cli.no_comments && !cli.remove_comments && !has_ext(&file, &["json"]);
    let mut set = |change_: Change, comment: &str| -> Result<()> {
        text = change(&file, &text, &change_, Some(comment).filter(|c| comments && !c.is_empty()))?;
        Ok(())
    };
    let schema = cli.schema || !cli.no_schema && !has_settings;
    if schema && (!yaml || !settings["$schema"].is_null()) {
        set(Change::Set("$schema", SCHEMA), "")?;
    }
    if !has_settings && settings["version"].is_null() {
        set(Change::Set("version", "0.2"), "The version of the configuration file format.")?;
    }
    if let Some(language) = cli.locale.as_deref().or(if has_settings { None } else { Some("en") }) {
        set(Change::Set("language", language), "The locale to use when spell checking. (e.g., en, en-GB, de-DE")?;
    }
    if !import.is_empty() {
        set(Change::Push("import", &imports(&import, &file, &cwd)?), "Configuration or packages to import.")?;
    }
    if !cli.dictionary.is_empty() {
        set(Change::Push("dictionaries", &cli.dictionary), "Enable the dictionaries.")?;
    }
    if cli.remove_comments {
        text = remove_comments(&file, &text)?;
    }
    if schema && yaml {
        text = set_yaml_schema(&text, SCHEMA, is_new);
    }
    if cli.stdout {
        let mut out = term::stdout();
        out.write_all(text.as_bytes())?;
        out.flush()?;
        return Ok(ExitCode::SUCCESS);
    }
    std::fs::create_dir_all(file.parent().unwrap_or(Path::new("/")))?;
    std::fs::write(&file, text).with_context(|| format!("Could not write {}", file.display()))?;
    Ok(ExitCode::SUCCESS)
}

/// A linked file and its settings.
struct Linked {
    file: PathBuf,
    settings: Result<Value>,
}

impl Linked {
    fn new(name: &str, dir: &Path, loader: &Loader) -> Linked {
        let file = resolve_path(name, dir);
        Linked { settings: loader.raw(&file), file }
    }
    fn text(&self, key: &str) -> Option<String> {
        self.settings.as_ref().ok()?[key].as_str().map(str::to_owned)
    }
    fn package(&self) -> Option<String> {
        let package: Value = serde_json::from_str(&read_text(&self.file.with_file_name("package.json")).ok()?).ok()?;
        package["name"].as_str().map(str::to_owned)
    }
    fn error(&self) -> String {
        if self.settings.is_err() { "Failed to read file.".into() } else { String::new() }
    }
    /// `removePathsFromGlobalImports`: name of the package, id, or end of the path with a folder.
    fn is(&self, name: &str) -> bool {
        let folder = Path::new(name).parent().is_some_and(|p| !p.as_os_str().is_empty());
        Some(name) == self.text("id").as_deref() || Some(name) == self.package().as_deref() || folder && self.file.ends_with(name.trim_start_matches("./"))
    }
}

/// Shows and changes the files that the settings of the user import.
pub fn link(cli: Link) -> Result<ExitCode> {
    let cwd = std::env::current_dir()?;
    let loader = Loader::new(None, &cwd.to_string_lossy());
    let (place, mut settings) = match global_file() {
        Some(found) => found,
        None => (global_places().into_iter().next().context("The home folder is not known")?, json!({})),
    };
    let names: Vec<String> = match &settings["import"] {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect(),
        _ => vec![],
    };
    let dir = place.parent().unwrap_or(Path::new("/"));
    let known: Vec<Linked> = names.iter().map(|n| Linked::new(n, dir, &loader)).collect();
    let mut out = term::stdout();
    let mut show = |header: &[&str], rows: Vec<Vec<String>>| -> Result<()> {
        let rows: Vec<Vec<Cell>> = rows.into_iter().map(|r| r.into_iter().map(Cell::Text).collect()).collect();
        for line in table(header, &rows, 0, &[], " | ", Paint(false)) {
            writeln!(out, "{line}")?;
        }
        Ok(())
    };
    let mut save = |list: Vec<String>| -> Result<()> {
        settings["import"] = list.into();
        std::fs::create_dir_all(dir)?;
        std::fs::write(&place, format!("{}\n", serde_json::to_string_pretty(&settings)?)).with_context(|| format!("Could not write {}", place.display()))
    };
    match cli.action.unwrap_or(LinkAction::List) {
        LinkAction::List => {
            let row = |l: &Linked| {
                let short = l.file.iter().rev().take(2).collect::<Vec<_>>().into_iter().rev().collect::<PathBuf>().display().to_string();
                let definitions = l.settings.as_ref().ok().and_then(|s| s["dictionaryDefinitions"].as_array());
                let names: Vec<&str> = definitions.into_iter().flatten().filter_map(|d| d["name"].as_str()).collect();
                vec![
                    l.text("id").unwrap_or_else(|| short.clone()),
                    l.package().unwrap_or_default(),
                    l.text("name").unwrap_or(short),
                    l.file.display().to_string(),
                    names.join(", "),
                    l.error(),
                ]
            };
            show(&["id", "package", "name", "filename", "dictionaries", "errors"], known.iter().map(row).collect())?;
        }
        LinkAction::Add { files } => {
            let new: Vec<Linked> = files.iter().map(|f| Linked::new(f, &cwd, &loader)).collect();
            println!("Adding:");
            show(&["filename", "errors"], new.iter().map(|l| vec![l.file.display().to_string(), l.error()]).collect())?;
            out.flush()?;
            if new.iter().any(|l| l.settings.is_err()) {
                bail!("Unable to resolve files.");
            }
            let mut list: Vec<String> = known.iter().map(|l| l.file.display().to_string()).collect();
            for l in new.iter().map(|l| l.file.display().to_string()) {
                if !list.contains(&l) {
                    list.push(l);
                }
            }
            save(list)?;
        }
        LinkAction::Remove { names: remove } => {
            println!("Removing:");
            let (gone, kept): (Vec<_>, Vec<_>) = known.iter().zip(names).partition(|(l, _)| remove.iter().any(|r| l.is(r.trim())));
            for (l, _) in &gone {
                writeln!(out, "{}", l.file.display())?;
            }
            if !gone.is_empty() {
                save(kept.into_iter().map(|k| k.1).collect())?;
            }
        }
    }
    out.flush()?;
    Ok(ExitCode::SUCCESS)
}
