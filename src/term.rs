//! Terminal output: safe text, colors and tables.
use crate::uni;
use std::io::{BufWriter, IsTerminal, Write};

/// Output to a terminal. Names and texts of a project could hold control codes, so only colors get through.
pub struct Screen<W: Write> {
    out: W,
    terminal: bool,
    /// Start of a color code or character that is not complete yet.
    open: Vec<u8>,
}

impl<W: Write> Screen<W> {
    pub fn new(out: W, terminal: bool) -> Self {
        Screen { out, terminal, open: vec![] }
    }

    /// Ends a line that the next one replaces.
    pub fn rewind(&mut self) -> std::io::Result<()> {
        self.out.write_all(b"\x1b[0K\r")
    }
}

impl<W: Write> Write for Screen<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if !self.terminal {
            return self.out.write(bytes);
        }
        let mut out = Vec::with_capacity(bytes.len());
        for &b in bytes {
            match (&self.open[..], b) {
                ([], 0x1b | 0xc2) => self.open.push(b),
                ([], b'\n' | b'\t') => out.push(b),
                ([], 0..0x20 | 0x7f) => out.extend("\u{fffd}".as_bytes()),
                ([], _) => out.push(b),
                // Control characters U+0080 to U+009F.
                ([0xc2], 0x80..0xa0) => {
                    out.extend("\u{fffd}".as_bytes());
                    self.open.clear();
                }
                ([0xc2], _) | ([0x1b, b'[', ..], b'm') => {
                    out.append(&mut self.open);
                    out.push(b);
                }
                ([0x1b], b'[') => self.open.push(b),
                ([0x1b, b'[', ..], b'0'..=b'9' | b';') if self.open.len() < 16 => self.open.push(b),
                _ => {
                    out.extend("\u{fffd}".as_bytes());
                    out.extend(&self.open[1..]);
                    self.open.clear();
                    out.extend(if b < 0x20 && b != b'\n' && b != b'\t' { "\u{fffd}".as_bytes() } else { std::slice::from_ref(&b) });
                }
            }
        }
        self.out.write_all(&out)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}

#[derive(Clone, Copy)]
pub struct Paint(pub bool);

impl Paint {
    pub fn wrap(&self, open: u8, close: u8, text: &str) -> String {
        if self.0 { self.codes(&format!("\x1b[{open}m"), &format!("\x1b[{close}m"), text) } else { text.to_owned() }
    }
    /// Colors end before each line break and start again after it.
    pub fn codes(&self, open: &str, close: &str, text: &str) -> String {
        if !self.0 || text.is_empty() || open.is_empty() {
            return text.to_owned();
        }
        // An inner color ends with the outer one.
        let text = if text.contains(close) { &text.replace(close, &format!("{close}{open}")) } else { text };
        let line_end = |crlf: &str| format!("{close}{crlf}{open}");
        let text = if text.contains('\n') { text.replace("\r\n", "\r").replace('\n', &line_end("\n")).replace('\r', &line_end("\r\n")) } else { text.to_owned() };
        format!("{open}{text}{close}")
    }
    pub fn red(&self, t: &str) -> String {
        self.wrap(31, 39, t)
    }
    pub fn green(&self, t: &str) -> String {
        self.wrap(32, 39, t)
    }
    pub fn yellow(&self, t: &str) -> String {
        self.wrap(33, 39, t)
    }
    pub fn white(&self, t: &str) -> String {
        self.wrap(37, 39, t)
    }
    pub fn cyan(&self, t: &str) -> String {
        self.wrap(36, 39, t)
    }
    pub fn gray(&self, t: &str) -> String {
        self.wrap(90, 39, t)
    }
}

/// Standard output and standard error.
pub type Out<T> = BufWriter<Screen<T>>;

pub fn stdout() -> Out<std::io::Stdout> {
    let out = std::io::stdout();
    let terminal = out.is_terminal();
    BufWriter::with_capacity(1 << 16, Screen::new(out, terminal))
}

pub fn stderr() -> Out<std::io::Stderr> {
    let out = std::io::stderr();
    let terminal = out.is_terminal();
    BufWriter::new(Screen::new(out, terminal))
}

/// Date as in `Date.toUTCString()`.
pub fn utc_date() -> String {
    let seconds = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let days = seconds / 86400;
    // Days since 1 March of the year 0, see "chrono-compatible low-level date algorithms".
    let z = days + 719468;
    let era = z / 146097;
    let doe = z % 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let year = yoe + era * 400 + (mp >= 10) as u64;
    const MONTHS: [&str; 12] = ["Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec", "Jan", "Feb"];
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    let time = seconds % 86400;
    format!("{}, {:02} {} {year} {:02}:{:02}:{:02} GMT", DAYS[(days % 7) as usize], doy - (153 * mp + 2) / 5 + 1, MONTHS[mp as usize], time / 3600, time / 60 % 60, time % 60)
}

/// `wordWrapAnsiText`: breaks a line at spaces, after commas and before `.word`.
pub fn wrap_words(text: &str, max: usize, indent: &str) -> String {
    if uni::len16(text) <= max {
        return text.to_owned();
    }
    static BREAK: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"\s+|,|\.\w").unwrap());
    let mut parts: Vec<&str> = vec![];
    let mut from = 0;
    for m in BREAK.find_iter(text) {
        // A part starts with the space or dot before it, and ends after a comma.
        let at = if m.as_str() == "," { m.end() } else { m.start() };
        if at > from {
            parts.push(&text[from..at]);
            from = at;
        }
    }
    parts.push(&text[from..]);
    let mut lines: Vec<String> = vec![];
    let mut line = String::new();
    for p in parts {
        if !line.is_empty() && width(&line) + width(p) > max {
            lines.push(std::mem::replace(&mut line, format!("{indent}{}", p.trim_start())));
        } else {
            line += p;
        }
    }
    lines.push(line);
    lines.join("\n")
}

/// Width for tables, if it is known.
pub fn columns() -> Option<usize> {
    let set = std::env::var("COLUMNS").ok().and_then(|c| c.trim().parse().ok()).filter(|n| *n > 0);
    set.or_else(|| Some(terminal_size::terminal_size_of(std::io::stdout())?.0.0 as usize))
}

/// Number of columns on a screen, without color codes and marks.
pub fn width(text: &str) -> usize {
    let mut code = false;
    let mut n = 0;
    for c in text.chars() {
        match c {
            '\x1b' => code = true,
            _ if code => code = c != 'm',
            '\t' => n += 1,
            '\0'..' ' => {}
            c => n += !uni::is(c, uni::M) as usize,
        }
    }
    n
}

pub fn pad(text: &str, to: usize) -> String {
    text.to_owned() + &" ".repeat(to.saturating_sub(width(text)))
}

/// `pruneTextEnd`
pub fn cut_end(text: &str, max: usize) -> String {
    if max == 0 || width(text) <= max {
        return text.to_owned();
    }
    let mut n = 0;
    let end = text.char_indices().find(|(_, c)| {
        n += width(c.encode_utf8(&mut [0; 4]));
        n > max - 1
    });
    format!("{}…", &text[..end.map_or(text.len(), |e| e.0)])
}

/// `pruneTextStart`
pub fn cut_start(text: &str, max: usize) -> String {
    if max == 0 || width(text) <= max {
        return text.to_owned();
    }
    let mut n = 0;
    let start = text.char_indices().rev().take_while(|(_, c)| {
        n += width(c.encode_utf8(&mut [0; 4]));
        n < max
    });
    format!("…{}", &text[start.last().map_or(text.len(), |s| s.0)..])
}

/// Cell of a table: the text to measure, and the text for the final width.
pub enum Cell<'a> {
    Text(String),
    Fit(Box<dyn Fn(Option<usize>) -> String + 'a>),
}

impl Cell<'_> {
    fn text(&self, width: Option<usize>) -> String {
        match self {
            Cell::Text(t) => width.map_or_else(|| t.clone(), |w| cut_end(t, w)),
            Cell::Fit(f) => f(width),
        }
    }
}

/// `tableToLines`: columns with one space between them, no wider than `total`.
pub fn table(header: &[&str], rows: &[Vec<Cell>], total: usize, limits: &[Option<usize>], gap: &str, paint: Paint) -> Vec<String> {
    let mut widths: Vec<usize> = header.iter().map(|h| width(h)).collect();
    for row in rows {
        row.iter().zip(&mut widths).for_each(|(c, w)| *w = (*w).max(width(&c.text(None))));
    }
    widths.iter_mut().zip(limits).for_each(|(w, l)| *w = l.map_or(*w, |l| l.min(*w)));
    let n = widths.len();
    if total > 0 {
        let line = total as isize - ((n - 1) * width(gap)) as isize;
        if line <= n as isize * 2 {
            let w = widths.iter().copied().min().unwrap_or(0).max(5);
            widths.fill(w);
        } else if n == 1 {
            widths[0] = line as usize;
        } else {
            while widths.iter().sum::<usize>() > line as usize {
                let need = widths.iter().sum::<usize>() - line as usize;
                let (mut first, mut second) = (0, 0);
                for i in 0..n {
                    if widths[i] > widths[first] {
                        (first, second) = (i, first);
                    } else if widths[i] > widths[second] {
                        second = i;
                    }
                }
                let by = (widths[first] - widths[second]).max(1);
                widths[first] -= by.min(need);
            }
        }
    }
    let line = |cells: Vec<String>| cells.join(gap).trim_end().to_owned();
    let mut out = vec![line(header.iter().zip(&widths).map(|(h, w)| paint.wrap(1, 22, &paint.wrap(4, 24, &pad(&cut_end(h, *w), *w)))).collect())];
    out.extend(rows.iter().map(|r| line(r.iter().zip(&widths).map(|(c, w)| pad(&c.text(Some(*w)), *w)).collect())));
    out
}

/// Older consoles of Windows show codes for colors as text until they are told not to.
#[cfg(windows)]
pub fn enable_codes() {
    use std::ffi::c_void;
    unsafe extern "system" {
        fn GetStdHandle(kind: u32) -> *mut c_void;
        fn GetConsoleMode(handle: *mut c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(handle: *mut c_void, mode: u32) -> i32;
    }
    // Output and errors.
    for kind in [-11i32 as u32, -12i32 as u32] {
        let mut mode = 0;
        // SAFETY: these functions check the handle, and `mode` lives until they return.
        unsafe {
            let handle = GetStdHandle(kind);
            if GetConsoleMode(handle, &mut mode) != 0 {
                SetConsoleMode(handle, mode | 4);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_codes() {
        let show = |parts: &[&str], terminal: bool| {
            let mut s = Screen::new(vec![], terminal);
            parts.iter().for_each(|p| s.write_all(p.as_bytes()).unwrap());
            String::from_utf8(s.out).unwrap()
        };
        assert_eq!(show(&["\x1b[31mé«\t", "x\x1b[", "39m\n"], true), "\x1b[31mé«\tx\x1b[39m\n");
        assert_eq!(show(&["a\x1b]0;t\x07b\x1b[2Jc\u{9b}2Jd\r"], true), "a\u{fffd}]0;t\u{fffd}b\u{fffd}[2Jc\u{fffd}2Jd\u{fffd}");
        assert_eq!(show(&["\x1b\x1b[5mz\x1b]52;c;x\x07"], true).matches('\x1b').count(), 0);
        assert_eq!(show(&["\x1b]0;t\x07"], false), "\x1b]0;t\x07");
    }
}
