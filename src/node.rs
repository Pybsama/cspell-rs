//! Runs JavaScript of a project with Node.js. Only `--allow-js` turns this on.
use crate::paths::PathText;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};

static ALLOWED: AtomicBool = AtomicBool::new(false);

pub fn allow(yes: bool) {
    ALLOWED.store(yes, Ordering::Relaxed);
}

pub fn allowed() -> bool {
    ALLOWED.load(Ordering::Relaxed)
}

/// `node` with a program as a module; `args` are in `process.argv` after the first item.
pub fn command(program: &str, args: &[&str]) -> Command {
    let mut c = Command::new("node");
    c.args(["--input-type=module", "-e", program, "--"]).args(args);
    c
}

/// Settings that a configuration file exports.
pub fn settings(path: &Path) -> Result<Value> {
    const PROGRAM: &str = r#"
        import { pathToFileURL } from "node:url";
        const [, file, mark] = process.argv;
        let r = await import(pathToFileURL(file).href);
        r = r.default ?? r;
        r = await (r.default ?? r);
        if (typeof r === "function") r = await r();
        const plain = (_, v) => v instanceof RegExp ? `\u0001/${v.source}/${v.flags}` : v instanceof Set ? [...v] : typeof v === "function" ? "[function]" : v;
        process.stdout.write(mark + (JSON.stringify(r, plain) ?? "null"), () => process.exit(0));
    "#;
    // The file can print something, too.
    let mark = format!("\n{:x}:", std::process::id() as u128 * std::time::UNIX_EPOCH.elapsed().map_or(1, |t| t.as_nanos()));
    let out = command(PROGRAM, &[&path.text(), &mark]).stdin(Stdio::null()).stderr(Stdio::piped()).output().context("Cannot start Node.js")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim_end());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let Some((_, json)) = text.rsplit_once(&mark) else { bail!("Node.js gave no settings") };
    Ok(serde_json::from_str(json)?)
}

/// Reporters of a project. They run in one Node.js process and get events as lines of JSON.
pub struct Scripts {
    child: Child,
    to: BufWriter<ChildStdin>,
    from: Receiver<Vec<u8>>,
    mark: Vec<u8>,
    /// Events were sent since the last wait.
    behind: bool,
    failed: bool,
}

/// `loadReporters`, `handleIssue` and `LintReporter` of cspell.
const REPORTERS: &str = r#"
    import { createRequire } from "node:module";
    import { pathToFileURL } from "node:url";
    import { isAbsolute, resolve } from "node:path";
    const [, mark] = process.argv;
    let reporters = [];
    async function load([name, dir, settings], config) {
        let id = name;
        if (/^\.{1,2}([\\/]|$)/.test(name) || isAbsolute(name)) id = pathToFileURL(resolve(dir, name)).href;
        else if (!/^(file|data|node):/.test(name)) {
            try { id = pathToFileURL(createRequire(pathToFileURL(dir + "/")).resolve(name)).href; } catch {}
        }
        try {
            const m = await import(id);
            return await (m.getReporter ?? m.default.getReporter)(settings ?? undefined, config);
        } catch (e) {
            throw new Error(`Failed to load reporter ${name}: ${`${e?.message ?? e}`.replace(/ imported from .*/s, "").replace(`'${resolve(dir, name)}'`, name)}`);
        }
    }
    function counts({ features }, issue, options) {
        if (issue.issueType === 1) return features?.issueType && options?.validateDirectives;
        if (features?.unknownWords || !options || issue.isFlagged || !options.unknownWords || options.unknownWords === "report-all") return true;
        if (issue.hasPreferredSuggestions && options.unknownWords !== "report-flagged") return true;
        return issue.hasSimpleSuggestions && options.unknownWords === "report-simple";
    }
    const events = {
        async load({ list, config }) {
            reporters = (await Promise.all(list.map((r) => load(r, { ...config, console })))).filter(Boolean);
        },
        info: ([message, type]) => reporters.forEach((r) => r.info?.(message, type)),
        debug: (message) => reporters.forEach((r) => r.debug?.(message)),
        error: ([message, reason]) => reporters.forEach((r) => r.error?.(message, new Error(reason))),
        begin: (step) => reporters.forEach((r) => r.progress?.(step)),
        end({ issues, reportIssueOptions, ...step }) {
            for (const r of reporters) r.progress?.(r.features ? { ...step, issues, reportIssueOptions } : { ...step });
            const options = reportIssueOptions ?? {};
            for (const issue of issues) {
                for (const r of reporters) {
                    if (!r.issue || !counts(r, issue, options)) continue;
                    r.issue(r.features?.contextGeneration || issue.context ? issue : { ...issue, context: issue.line }, options);
                }
            }
        },
        async result(r) {
            r.filesWithIssues = new Set(r.filesWithIssues);
            await Promise.all(reporters.map((x) => x.result?.(r)));
        },
        wait: (_, error) => process.stdout.write(mark + JSON.stringify(error ?? null) + "\n"),
    };
    let error;
    async function run(line) {
        const [name, value] = JSON.parse(line);
        if (name === "wait") return events.wait(value, error);
        if (error) return;
        try {
            await events[name](value);
        } catch (e) {
            error = name === "load" ? e.message : `A reporter failed: ${e?.stack ?? e}`;
        }
    }
    let parts = [];
    for await (let data of process.stdin) {
        for (let i; (i = data.indexOf(10)) >= 0; data = data.subarray(i + 1)) {
            const line = Buffer.concat([...parts, data.subarray(0, i)]).toString();
            parts = [];
            await run(line);
        }
        parts.push(data);
    }
"#;

impl Scripts {
    /// Loads reporters: name, folder to find it from, and settings.
    pub fn new(list: &[(String, PathBuf, Value)], config: Value, color: bool, out: &mut dyn Write) -> Result<Scripts> {
        let mark = format!("\u{1}{:x}:", std::process::id() as u128 * std::time::UNIX_EPOCH.elapsed().map_or(1, |t| t.as_nanos()));
        let mut command = command(REPORTERS, &[&mark]);
        if color {
            command.env_remove("NO_COLOR").env("FORCE_COLOR", std::env::var("FORCE_COLOR").unwrap_or_else(|_| "1".into()));
        }
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().context("Reporters need Node.js, which cannot be started")?;
        let mut stdout = child.stdout.take().context("no output")?;
        let (send, from) = channel();
        std::thread::spawn(move || {
            let mut buffer = vec![0; 1 << 16];
            while let Ok(n @ 1..) = stdout.read(&mut buffer) {
                if send.send(buffer[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        let to = BufWriter::with_capacity(1 << 16, child.stdin.take().context("no input")?);
        let mut scripts = Scripts { child, to, from, mark: mark.into_bytes(), behind: false, failed: false };
        scripts.send("load", &json!({ "list": list, "config": config }));
        scripts.wait(out)?;
        Ok(scripts)
    }

    pub fn send(&mut self, name: &str, value: &Value) {
        self.behind = true;
        // The next `wait` finds out why the process is gone.
        self.failed |= serde_json::to_writer(&mut self.to, &(name, value)).is_err() || self.to.write_all(b"\n").is_err();
    }

    /// Shows what the reporters printed so far.
    pub fn show(&mut self, out: &mut dyn Write) -> Result<()> {
        self.from.try_iter().try_for_each(|b| out.write_all(&b))?;
        Ok(())
    }

    /// Waits until the reporters are done with all events, so that their output comes before what is printed next.
    pub fn wait(&mut self, out: &mut dyn Write) -> Result<()> {
        if !self.behind {
            return Ok(());
        }
        self.send("wait", &Value::Null);
        self.behind = false;
        let _ = self.to.flush();
        let mut text = vec![];
        loop {
            let Ok(more) = self.from.recv() else {
                out.write_all(&text)?;
                bail!("The process of the reporters ended too early");
            };
            text.extend(more);
            let Some(at) = memchr::memmem::find(&text, &self.mark) else { continue };
            let answer = &text[at + self.mark.len()..];
            if let Some(end) = memchr::memchr(b'\n', answer) {
                out.write_all(&text[..at])?;
                let error: Option<String> = serde_json::from_slice(&answer[..end])?;
                out.write_all(&answer[end + 1..])?;
                return error.map_or(Ok(()), |e| bail!("{e}"));
            }
        }
    }

    /// Sends the totals. The result tells whether the reporters want the run to fail.
    pub fn finish(mut self, result: &Value, out: &mut dyn Write) -> Result<bool> {
        self.send("result", result);
        self.wait(out)?;
        drop(self.to);
        // A reporter can go on for a while.
        for b in self.from {
            out.write_all(&b)?;
        }
        Ok(!self.child.wait()?.success())
    }
}
