//! Text of a problem, made from a template such as `{green $filename}:$row - $message`.
use crate::check::Problem;
use crate::dict::Suggestion;
use crate::term::Paint;
use crate::uni;
use anyhow::{Result, bail};
use regex::Regex;
use std::sync::LazyLock;

pub const HELP: &str = "Issue Template:
  Use \"--issue-template\" to set the text to show for each problem.

  The template can contain:
  - $filename - the file name
  - $row - the line number
  - $col - the column number
  - $text - the word
  - $message - \"Unknown word\", \"Forbidden word\" and so on
  - $messageColored - the message with a color for its kind
  - $uri - the address of the file
  - $suggestions - suggestions for the word, if requested
  - $quickFix - known fixes of the word
  - $contextFull, $contextLeft, $contextRight - the text around the word
  - $padContext, $padRowCol - spaces that line up the columns

  Colors: `{<style[.style]> <text>}`, with the styles
  - `bold`, `italic`, `underline`, `strikethrough`, `dim`, `inverse`
  - `black`, `red`, `green`, `yellow`, `blue`, `magenta`, `cyan`, `white`, and `rgb(r,g,b)` or `#rrggbb`

  Example:
    --issue-template '{green $filename}:{yellow $row}:{yellow $col} $message {red $text} $quickFix {dim $suggestions}'
";

pub const ISSUE: &str = "{green $filename}:{yellow $row:$col} - $message ({red $text}) $quickFix";
pub const NO_FIX: &str = "{green $filename}:{yellow $row:$col} - $message ({red $text})";
pub const SUGGESTIONS: &str = "{green $filename}:{yellow $row:$col} - $message ({red $text}) Suggestions: {yellow [$suggestions]}";
pub const CONTEXT: &str = "{green $filename}:{yellow $row:$col} $padRowCol- $message ({red $text})$padContext -- {gray $contextLeft}{red {underline $text}}{gray $contextRight}";
pub const CONTEXT_SUGGESTIONS: &str = "{green $filename}:{yellow $row:$col} $padRowCol- $message ({red $text})$padContext -- {gray $contextLeft}{red {underline $text}}{gray $contextRight}\n\t Suggestions: {yellow [$suggestions]}";
pub const LEGACY: &str = "{green $filename}[$row, $col]: $message: {red $text}";
pub const WORDS: &str = "$text";

const NAMES: [&str; 14] = [
    "$col", "$contextFull", "$contextLeft", "$contextRight", "$filename", "$padContext", "$padRowCol", "$row", "$suggestions", "$text", "$uri", "$quickFix", "$message", "$messageColored",
];
const MESSAGES: [&str; 3] = ["Unknown word", "Forbidden word", "Unknown CSpell directive"];

type Codes = (String, String);

fn style(name: &str, args: &str) -> Option<Codes> {
    const COLORS: [&str; 8] = ["black", "red", "green", "yellow", "blue", "magenta", "cyan", "white"];
    let plain = |open: u32, close: u32| Some((format!("\x1b[{open}m"), format!("\x1b[{close}m")));
    let numbers: Vec<u32> = args.split(',').filter_map(|a| a.trim().parse().ok()).collect();
    let hex = || u32::from_str_radix(args.trim().trim_matches(['"', '\'']).trim_start_matches('#').get(..6)?, 16).ok().map(|n| [n >> 16 & 255, n >> 8 & 255, n & 255]);
    let fixed = |code: u32, back: u32| Some((format!("\x1b[{};5;{code}m", 38 + back), format!("\x1b[{}m", 39 + back)));
    let rgb = || numbers.get(..3).map(|n| [n[0], n[1], n[2]]);
    match name {
        "reset" => plain(0, 0),
        "bold" => plain(1, 22),
        "dim" => plain(2, 22),
        "italic" => plain(3, 23),
        "underline" => plain(4, 24),
        "overline" => plain(53, 55),
        "inverse" => plain(7, 27),
        "hidden" => plain(8, 28),
        "strikethrough" => plain(9, 29),
        "gray" | "grey" => plain(90, 39),
        "bgGray" | "bgGrey" => plain(100, 49),
        "rgb" => fixed(ansi256(rgb()?), 0),
        "bgRgb" => fixed(ansi256(rgb()?), 10),
        "hex" => fixed(ansi256(hex()?), 0),
        "bgHex" => fixed(ansi256(hex()?), 10),
        "ansi256" => fixed(*numbers.first()?, 0),
        "bgAnsi256" => fixed(*numbers.first()?, 10),
        _ => {
            let (color, bright) = name.strip_suffix("Bright").map_or((name, 0), |n| (n, 60));
            let (color, back) = color.strip_prefix("bg").map_or((color.to_owned(), 0), |n| (n.to_lowercase(), 10));
            if back > 0 && !name[2..].starts_with(|c: char| c.is_ascii_uppercase()) {
                return None;
            }
            let i = COLORS.iter().position(|c| *c == color)? as u32;
            plain(30 + i + bright + back, 39 + back)
        }
    }
}

/// Nearest of the 256 colors that terminals have.
fn ansi256([r, g, b]: [u32; 3]) -> u32 {
    if r >> 4 == g >> 4 && g >> 4 == b >> 4 {
        return match r {
            0..8 => 16,
            249.. => 231,
            _ => ((r - 8) as f64 / 247.0 * 24.0).round() as u32 + 232,
        };
    }
    let part = |v: u32| (v as f64 / 255.0 * 5.0).round() as u32;
    16 + 36 * part(r) + 6 * part(g) + part(b)
}

fn parse_styles(text: &str) -> Result<Vec<(String, Codes)>> {
    static PART: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\.?(?:#([0-9a-fA-F]{6})?(?::([0-9a-fA-F]{6}))?|(\w+)(?:\(([^)]*)\))?)").unwrap());
    let mut out = vec![];
    let mut rest = text;
    while let Some(m) = PART.captures(rest).filter(|m| !m[0].is_empty()) {
        rest = &rest[m[0].len()..];
        let mut add = |name: &str, args: &str| {
            let Some(codes) = style(name, args) else { bail!("Unknown Chalk style: {name}") };
            out.push((name.to_owned(), codes));
            Ok(())
        };
        if let Some(name) = m.get(3) {
            add(name.as_str(), m.get(4).map_or("", |a| a.as_str()))?;
        } else {
            m.get(1).map(|c| add("hex", c.as_str())).transpose()?;
            m.get(2).map(|c| add("bgHex", c.as_str())).transpose()?;
        }
    }
    if !rest.is_empty() {
        bail!("Unknown Chalk style: {rest}");
    }
    Ok(out)
}

/// Turns `{style text}` into color codes, as `chalk-template` does.
fn colors(text: &str, paint: Paint) -> Result<String> {
    static OPEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\{(~)?(#?[\w:]+(?:\([^)]*\))?(?:\.#?[\w:]+(?:\([^)]*\))?)*)").unwrap());
    static ESCAPE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\\(?:u([0-9a-fA-F]{4})|u\{([0-9a-fA-F]{1,6})\}|x([0-9a-fA-F]{2})|([^\n\r]))").unwrap());
    let mut layers: Vec<(bool, Vec<(String, Codes)>)> = vec![];
    let (mut out, mut chunk) = (String::new(), String::new());
    let flush = |layers: &[(bool, Vec<(String, Codes)>)], chunk: &mut String, out: &mut String| {
        let mut active: Vec<(&str, Option<&Codes>)> = vec![];
        for (off, styles) in layers {
            for (name, codes) in styles {
                let value = (!off).then_some(codes);
                match active.iter_mut().find(|a| a.0 == name) {
                    Some(a) => a.1 = value,
                    None => active.push((name, value)),
                }
            }
        }
        let codes: Vec<&Codes> = active.into_iter().filter_map(|a| a.1).collect();
        let open: String = codes.iter().map(|c| c.0.as_str()).collect();
        let close: String = codes.iter().rev().map(|c| c.1.as_str()).collect();
        out.push_str(&paint.codes(&open, &close, &std::mem::take(chunk)));
    };
    let mut at = 0;
    while let Some(c) = uni::char_at(text, at) {
        let rest = &text[at..];
        if let Some(m) = ESCAPE.captures(rest) {
            at += m[0].len();
            let code = m.get(1).or(m.get(2)).or(m.get(3)).and_then(|h| char::from_u32(u32::from_str_radix(h.as_str(), 16).ok()?));
            chunk.push(code.unwrap_or_else(|| match m.get(4).and_then(|c| c.as_str().chars().next()).unwrap_or('\u{fffd}') {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'b' => '\u{8}',
                'f' => '\u{c}',
                'v' => '\u{b}',
                '0' => '\0',
                'e' => '\x1b',
                'a' => '\u{7}',
                c => c,
            }));
            continue;
        }
        if let Some(m) = OPEN.captures(rest) {
            let after = &rest[m[0].len()..];
            let blank = after.starts_with([' ', '\t']);
            if blank || after.starts_with('\n') || after.starts_with("\r\n") {
                flush(&layers, &mut chunk, &mut out);
                layers.push((m.get(1).is_some(), parse_styles(&m[2])?));
                at += m[0].len() + blank as usize;
                continue;
            }
        }
        if c == '}' {
            if layers.is_empty() {
                bail!("Found extraneous }} in Chalk template literal");
            }
            flush(&layers, &mut chunk, &mut out);
            layers.pop();
        } else {
            chunk.push(c);
        }
        at += c.len_utf8();
    }
    out += &chunk;
    if !layers.is_empty() {
        let n = layers.len();
        bail!("Chalk template literal is missing {n} closing bracket{} (`}}`)", if n == 1 { "" } else { "s" });
    }
    Ok(out)
}

/// Text, and the number of the value that follows it.
type Parts = Vec<(String, Option<usize>)>;

fn split(text: &str) -> Parts {
    let word = |i: usize| text.as_bytes().get(i).is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
    let mut out = vec![];
    let (mut from, mut at) = (0, 0);
    while let Some(i) = text[at..].find('$').map(|i| at + i) {
        match NAMES.iter().position(|n| text[i..].starts_with(n) && !word(i + n.len())) {
            Some(n) => {
                out.push((text[from..i].to_owned(), Some(n)));
                from = i + NAMES[n].len();
                at = from;
            }
            None => at = i + 1,
        }
    }
    out.push((text[from..].to_owned(), None));
    out
}

pub struct Template {
    /// For each message.
    parts: Vec<Parts>,
    paint: Paint,
    /// Whether the text around a word is shown.
    pub context: bool,
}

/// What a template needs besides the problem.
pub struct Place<'a> {
    pub name: &'a str,
    pub uri: &'a str,
    /// Length of the longest word so far.
    pub width: usize,
}

impl Template {
    pub fn new(text: &str, paint: Paint) -> Result<Template> {
        static UNKNOWN: LazyLock<Regex> = LazyLock::new(|| Regex::new("(?i-u)[$][a-z]+").unwrap());
        let rest: String = split(&colors(text, Paint(false))?).into_iter().map(|p| p.0 + " ").collect();
        let unknown: Vec<String> = UNKNOWN.find_iter(&rest).map(|m| format!("'{}'", m.as_str())).collect();
        if !unknown.is_empty() {
            bail!("Unresolved template variable{}: {}", if unknown.len() > 1 { "s" } else { "" }, unknown.join(", "));
        }
        let parts = MESSAGES.iter().enumerate().map(|(i, m)| {
            let colored = if i == 1 { format!("{{yellow {m}}}") } else { (*m).to_owned() };
            Ok(split(&colors(&text.replace("$messageColored", &colored), paint)?))
        });
        Ok(Template { parts: parts.collect::<Result<_>>()?, paint, context: text.contains("$context") })
    }

    pub fn show(&self, p: &Problem, place: &Place, suggestions: &[Suggestion]) -> String {
        let len = uni::len16(&p.text);
        let message = if p.directive { 2 } else { p.flagged as usize };
        let digits = p.row.to_string().len() + p.col.to_string().len();
        let (left, word, right) = p.context.as_ref().map_or(("", "", ""), |c| (&c.0, &c.1, &c.2));
        let one = |s: &Suggestion| if s.fix { self.paint.wrap(3, 23, &self.paint.wrap(1, 22, s.shown())) + "*" } else { s.shown().to_owned() };
        let fixes: Vec<String> = suggestions.iter().filter(|s| s.fix).map(|s| self.paint.wrap(3, 23, &self.paint.yellow(s.shown()))).collect();
        let mut out = String::new();
        for (text, value) in &self.parts[message] {
            out += text;
            match value {
                None => {}
                Some(0) => out += &p.col.to_string(),
                Some(1) => out += &clean(&format!("{left}{word}{right}")),
                Some(2) => out += &clean(left),
                Some(3) => out += &clean(right),
                Some(4) => out += place.name,
                Some(5) => out += &" ".repeat(place.width.saturating_sub(len)),
                Some(6) => out += &" ".repeat(8usize.saturating_sub(digits).max(1)),
                Some(7) => out += &p.row.to_string(),
                Some(8) => out += &suggestions.iter().map(one).collect::<Vec<_>>().join(", "),
                Some(9) => out += &p.text,
                Some(10) => out += place.uri,
                Some(11) if fixes.is_empty() => {}
                Some(11) => out += &format!("fix: ({})", fixes.join(", ")),
                Some(_) => out += MESSAGES[message],
            }
        }
        out.truncate(out.trim_end_matches(uni::is_js_space).len());
        out
    }
}

/// `t.replace(/\s+/, ' ')`: only the first run of spaces.
fn clean(t: &str) -> String {
    let Some(a) = t.find(uni::is_js_space) else { return t.to_owned() };
    format!("{} {}", &t[..a], t[a..].trim_start_matches(uni::is_js_space))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn styles() {
        let on = |t: &str| colors(t, Paint(true)).map_err(|e| e.to_string());
        assert_eq!(on("{red.bold a}b"), Ok("\x1b[31m\x1b[1ma\x1b[22m\x1b[39mb".into()));
        assert_eq!(on("{red a{bold b}}"), Ok("\x1b[31ma\x1b[39m\x1b[31m\x1b[1mb\x1b[22m\x1b[39m".into()));
        assert_eq!(on("{red a{~red b}}\\{x"), Ok("\x1b[31ma\x1b[39mb{x".into()));
        assert_eq!(on("{rgb(200, 128, 50) a}{#c88032 b}"), Ok("\x1b[38;5;179ma\x1b[39m\x1b[38;5;179mb\x1b[39m".into()));
        assert_eq!(on("{nope a}"), Err("Unknown Chalk style: nope".into()));
        assert!(on("{red a").is_err() && on("a}").is_err() && Template::new("$foo", Paint(true)).is_err());
    }
}
