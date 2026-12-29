//! Parser for the part of JavaScript and TypeScript that configuration files use.
use std::rc::Rc;

pub type Name = Rc<str>;
/// Place in the text, in bytes.
pub type Pos = usize;

#[derive(Debug)]
pub enum Expr {
    Undefined,
    Null,
    Bool(bool),
    Num(f64),
    Str(Name),
    /// Texts and the values between them; the texts as written, too.
    Template(Vec<(Name, Name)>, Vec<Expr>),
    Tagged(Box<Expr>, Box<Expr>, Pos),
    Regex(Name, Name),
    Name(Name, Pos),
    /// `import.meta`
    Meta,
    Array(Vec<Item>),
    Object(Vec<Prop>),
    Member(Box<Expr>, Box<Expr>, bool, Pos),
    Call(Box<Expr>, Vec<Item>, bool, Pos),
    New(Box<Expr>, Vec<Item>, Pos),
    /// End of a chain with `?.`
    Chain(Box<Expr>),
    Func(Rc<Func>),
    Unary(&'static str, Box<Expr>),
    Binary(&'static str, Box<Expr>, Box<Expr>, Pos),
    Cond(Box<Expr>, Box<Expr>, Box<Expr>),
    Assign(Box<Expr>, &'static str, Box<Expr>, Pos),
}

#[derive(Debug)]
pub enum Item {
    One(Expr),
    Spread(Expr),
}

#[derive(Debug)]
pub enum Prop {
    Pair(Expr, Expr),
    Spread(Expr),
}

#[derive(Debug)]
pub enum Pattern {
    Name(Name),
    /// Keys, targets and defaults.
    Object(Vec<(Expr, Pattern)>, Option<Name>),
    Array(Vec<Option<Pattern>>),
    Default(Box<Pattern>, Expr),
    Rest(Box<Pattern>),
}

#[derive(Debug)]
pub struct Func {
    pub params: Vec<Pattern>,
    pub body: Vec<Stmt>,
}

#[derive(Debug)]
pub enum Stmt {
    Let(Pattern, Expr),
    Func(Name, Rc<Func>),
    Expr(Expr),
    Return(Expr),
    If(Expr, Vec<Stmt>, Vec<Stmt>),
    /// `of` or `in`
    For(Pattern, Expr, Vec<Stmt>, bool),
    Block(Vec<Stmt>),
    Throw(Pos),
    /// Names in the module and here; `*` is the whole module.
    Import(Vec<(Name, Name)>, Name, Pos),
    /// Names here and outside, perhaps of another module.
    Export(Vec<(Name, Name)>, Option<Name>, Pos),
    ExportDefault(Expr),
    ExportAll(Name, Pos),
}

pub struct Error {
    pub at: Pos,
    pub text: String,
}

type Result<T> = std::result::Result<T, Error>;

const MAX_DEPTH: usize = 200;
const MAX_CHAIN: usize = 500;

struct Parser<'a> {
    src: &'a str,
    at: usize,
    depth: usize,
    ts: bool,
    modern: bool,
    /// Place after the last line break and the space that follows it.
    line: usize,
}

/// Statements of a file, and whether it uses `import` or `export`.
pub fn parse(src: &str, ts: bool) -> Result<(Vec<Stmt>, bool)> {
    let mut p = Parser { src, at: 0, depth: 0, ts, modern: false, line: usize::MAX };
    if src.starts_with("#!") {
        p.at = src.find('\n').unwrap_or(src.len());
    }
    let mut out = vec![];
    while !p.end()? {
        p.statement(&mut out, true)?;
    }
    Ok((out, p.modern))
}

fn is_start(c: char) -> bool {
    c == '$' || c == '_' || c.is_alphabetic()
}

fn is_part(c: char) -> bool {
    is_start(c) || c.is_numeric() || matches!(c, '\u{200c}' | '\u{200d}')
}

/// Operators of two operands with their strength.
const BINARY: [(&str, u8); 27] = [
    (">>>=", 0),
    ("...", 0),
    ("&&=", 0),
    ("||=", 0),
    ("??=", 0),
    ("===", 6),
    ("!==", 6),
    ("**", 10),
    ("==", 6),
    ("!=", 6),
    ("<=", 7),
    (">=", 7),
    ("&&", 2),
    ("||", 1),
    ("??", 1),
    ("+=", 0),
    ("-=", 0),
    ("*=", 0),
    ("/=", 0),
    ("=>", 0),
    ("<", 7),
    (">", 7),
    ("+", 8),
    ("-", 8),
    ("*", 9),
    ("/", 9),
    ("%", 9),
];

impl<'a> Parser<'a> {
    fn fail<T>(&self, text: impl Into<String>) -> Result<T> {
        Err(Error { at: self.at, text: text.into() })
    }

    fn rest(&self) -> &'a str {
        &self.src[self.at..]
    }

    /// Skips white space and comments; true if there is a line break before the next code.
    fn space(&mut self) -> Result<bool> {
        let from = self.at;
        loop {
            let r = self.rest();
            self.at += r.len() - r.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}').len();
            let r = self.rest();
            if r.starts_with("//") {
                self.at += r.find('\n').unwrap_or(r.len());
            } else if r.starts_with("/*") {
                match r.find("*/") {
                    Some(n) => self.at += n + 2,
                    None => return self.fail("a comment does not end"),
                }
            } else {
                if self.src[from..self.at].contains('\n') {
                    self.line = self.at;
                }
                return Ok(self.line == self.at);
            }
        }
    }

    fn end(&mut self) -> Result<bool> {
        self.space()?;
        Ok(self.at == self.src.len())
    }

    fn peek(&mut self) -> Result<Option<char>> {
        self.space()?;
        Ok(self.rest().chars().next())
    }

    /// Takes a sign; not a part of a longer one.
    fn sign(&mut self, s: &str) -> Result<bool> {
        self.space()?;
        let found = self.rest().starts_with(s);
        if found {
            self.at += s.len();
        }
        Ok(found)
    }

    fn need(&mut self, s: &str) -> Result<()> {
        if self.sign(s)? { Ok(()) } else { self.fail(format!("expected \"{s}\"")) }
    }

    fn peek_word(&mut self) -> Result<&'a str> {
        self.space()?;
        let r = self.rest();
        if !r.starts_with(is_start) {
            return Ok("");
        }
        Ok(&r[..r.find(|c| !is_part(c)).unwrap_or(r.len())])
    }

    fn word(&mut self, w: &str) -> Result<bool> {
        let found = self.peek_word()? == w;
        if found {
            self.at += w.len();
        }
        Ok(found)
    }

    fn name(&mut self) -> Result<Name> {
        let w = self.peek_word()?;
        if w.is_empty() {
            return self.fail("expected a name");
        }
        self.at += w.len();
        Ok(w.into())
    }

    fn deeper<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.depth >= MAX_DEPTH {
            return self.fail("too many nested values");
        }
        self.depth += 1;
        let out = f(self);
        self.depth -= 1;
        out
    }

    fn end_of_statement(&mut self) -> Result<()> {
        let line = self.space()?;
        if line || self.sign(";")? || self.rest().is_empty() || self.rest().starts_with('}') { Ok(()) } else { self.fail("unexpected code") }
    }

    fn string(&mut self) -> Result<Name> {
        self.space()?;
        let Some(quote) = self.rest().chars().next().filter(|c| matches!(c, '"' | '\'')) else { return self.fail("expected a string") };
        self.at += 1;
        let mut out = String::new();
        loop {
            match self.rest().chars().next() {
                None | Some('\n') => return self.fail("a string does not end"),
                Some('\\') => self.escape(&mut out)?,
                Some(c) => {
                    self.at += c.len_utf8();
                    if c == quote {
                        return Ok(out.into());
                    }
                    out.push(c);
                }
            }
        }
    }

    fn escape(&mut self, out: &mut String) -> Result<()> {
        self.at += 1;
        let Some(c) = self.rest().chars().next() else { return self.fail("a string does not end") };
        self.at += c.len_utf8();
        match c {
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            'b' => out.push('\u{8}'),
            'f' => out.push('\u{c}'),
            'v' => out.push('\u{b}'),
            '0' if !self.rest().starts_with(|c: char| c.is_ascii_digit()) => out.push('\0'),
            '\r' if self.rest().starts_with('\n') => self.at += 1,
            '\n' | '\r' => {}
            'x' | 'u' => {
                let first = self.hex(c)?;
                let code = if (0xd800..0xdc00).contains(&first) && self.rest().starts_with("\\u") {
                    self.at += 2;
                    let second = self.hex('u')?;
                    0x10000 + ((first - 0xd800) << 10) + second.wrapping_sub(0xdc00) % 0x400
                } else {
                    first
                };
                out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
            }
            '1'..='9' => return self.fail("unknown escape in a string"),
            c => out.push(c),
        }
        Ok(())
    }

    fn hex(&mut self, kind: char) -> Result<u32> {
        let r = self.rest();
        let (digits, len) = if kind == 'u' && r.starts_with('{') {
            let end = r.find('}').unwrap_or(0);
            (r.get(1..end), end + 1)
        } else {
            let n = if kind == 'x' { 2 } else { 4 };
            (r.get(..n), n)
        };
        match digits.filter(|d| d.bytes().all(|b| b.is_ascii_hexdigit())).and_then(|d| u32::from_str_radix(d, 16).ok()) {
            Some(n) => {
                self.at += len;
                Ok(n)
            }
            None => self.fail("unknown escape in a string"),
        }
    }

    fn template(&mut self) -> Result<Expr> {
        self.at += 1;
        let (mut texts, mut values) = (vec![], vec![]);
        let (mut text, mut from) = (String::new(), self.at);
        loop {
            let r = self.rest();
            if r.starts_with('`') || r.starts_with("${") {
                texts.push((text.as_str().into(), self.src[from..self.at].into()));
                if r.starts_with('`') {
                    self.at += 1;
                    return Ok(Expr::Template(texts, values));
                }
                self.at += 2;
                values.push(self.expr()?);
                self.need("}")?;
                (text, from) = (String::new(), self.at);
                continue;
            }
            match r.chars().next() {
                None => return self.fail("a string does not end"),
                Some('\\') => self.escape(&mut text)?,
                Some(c) => {
                    self.at += c.len_utf8();
                    text.push(c);
                }
            }
        }
    }

    fn regex(&mut self) -> Result<Expr> {
        let r = &self.rest()[1..];
        let (mut class, mut skip) = (false, false);
        for (i, c) in r.char_indices() {
            match c {
                '\n' => break,
                _ if skip => skip = false,
                '\\' => skip = true,
                '[' => class = true,
                ']' => class = false,
                '/' if !class => {
                    let flags = &r[i + 1..];
                    let flags = &flags[..flags.find(|c| !is_part(c)).unwrap_or(flags.len())];
                    self.at += i + 2 + flags.len();
                    return Ok(Expr::Regex(r[..i].into(), flags.into()));
                }
                _ => {}
            }
        }
        self.fail("a regular expression does not end")
    }

    fn number(&mut self) -> Result<Expr> {
        let r = self.rest();
        let lower = r.get(..2).unwrap_or("").to_ascii_lowercase();
        if let Some((_, base)) = [("0x", 16), ("0o", 8), ("0b", 2)].iter().find(|(p, _)| *p == lower) {
            let digits = &r[2..];
            let len = digits.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(digits.len());
            self.at += 2 + len;
            return match u64::from_str_radix(&digits[..len].replace('_', ""), *base) {
                Ok(n) => Ok(Expr::Num(n as f64)),
                Err(_) => self.fail("unknown number"),
            };
        }
        let b = r.as_bytes();
        let mut i = 0;
        while i < b.len() && (b[i].is_ascii_digit() || matches!(b[i], b'.' | b'_' | b'e' | b'E') || matches!(b[i], b'+' | b'-') && matches!(b[i - 1], b'e' | b'E')) {
            i += 1;
        }
        self.at += i;
        match r[..i].replace('_', "").parse() {
            Ok(n) if !self.rest().starts_with(is_start) => Ok(Expr::Num(n)),
            _ => self.fail("unknown number"),
        }
    }

    // Types are skipped.

    fn skip_type(&mut self) -> Result<()> {
        self.deeper(|p| {
            let _ = p.sign("|")? || p.sign("&")?;
            loop {
                p.one_type()?;
                p.space()?;
                let r = p.rest();
                if r.starts_with('|') && !r.starts_with("||") || r.starts_with('&') && !r.starts_with("&&") {
                    p.at += 1;
                } else if p.peek_word()? == "extends" {
                    return p.fail("unknown type");
                } else {
                    return Ok(());
                }
            }
        })
    }

    fn one_type(&mut self) -> Result<()> {
        while ["keyof", "typeof", "readonly", "unique", "infer"].contains(&self.peek_word()?) {
            self.name()?;
        }
        match self.peek()? {
            Some('(' | '{' | '[') => {
                let round = self.rest().starts_with('(');
                self.balanced()?;
                if round && self.sign("=>")? {
                    return self.skip_type();
                }
            }
            Some('"' | '\'') => drop(self.string()?),
            Some('`') => drop(self.template()?),
            Some(c) if c.is_ascii_digit() || c == '-' => {
                let _ = self.sign("-")?;
                self.number()?;
            }
            _ => {
                self.name()?;
                while self.rest().starts_with('.') {
                    self.at += 1;
                    self.name()?;
                }
            }
        }
        loop {
            // A line break ends a type before a bracket.
            let r = self.rest();
            if r.starts_with('<') || r.starts_with('[') {
                self.balanced()?;
            } else {
                return Ok(());
            }
        }
    }

    /// Skips brackets with everything between them.
    fn balanced(&mut self) -> Result<()> {
        let mut open = vec![];
        loop {
            self.space()?;
            let Some(c) = self.rest().chars().next() else { return self.fail("a bracket is not closed") };
            match c {
                '"' | '\'' => drop(self.string()?),
                '`' => drop(self.template()?),
                '=' if self.rest().starts_with("=>") => self.at += 2,
                _ => {
                    self.at += c.len_utf8();
                    match c {
                        '(' => open.push(')'),
                        '{' => open.push('}'),
                        '[' => open.push(']'),
                        '<' => open.push('>'),
                        ')' | '}' | ']' | '>' if open.pop() != Some(c) => return self.fail("unexpected bracket"),
                        _ => {}
                    }
                    if open.is_empty() {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// Runs `f`, and goes back if it fails or returns `None`.
    fn attempt<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<Option<T>>) -> Option<T> {
        let (at, depth) = (self.at, self.depth);
        let out = f(self).ok().flatten();
        if out.is_none() {
            (self.at, self.depth) = (at, depth);
        }
        out
    }

    /// `: type` after a name.
    fn annotation(&mut self) -> Result<()> {
        if self.ts {
            self.space()?;
            let r = self.rest();
            if r.starts_with(':') || r.starts_with("?:") {
                self.at += 1 + r.starts_with('?') as usize;
                self.skip_type()?;
            } else if r.starts_with("?,") || r.starts_with("?)") {
                self.at += 1;
            }
        }
        Ok(())
    }

    // Statements.

    fn block(&mut self) -> Result<Vec<Stmt>> {
        self.need("{")?;
        let mut out = vec![];
        self.deeper(|p| {
            while !p.sign("}")? {
                if p.rest().is_empty() {
                    return p.fail("a bracket is not closed");
                }
                p.statement(&mut out, false)?;
            }
            Ok(out)
        })
    }

    /// The part after `if (…)` and the like.
    fn body(&mut self) -> Result<Vec<Stmt>> {
        let mut out = vec![];
        self.deeper(|p| p.statement(&mut out, false))?;
        Ok(out)
    }

    fn statement(&mut self, out: &mut Vec<Stmt>, top: bool) -> Result<()> {
        if self.sign(";")? {
            return Ok(());
        }
        if self.peek()? == Some('{') {
            out.push(Stmt::Block(self.block()?));
            return Ok(());
        }
        let start = self.at;
        let word = self.peek_word()?;
        self.at += word.len();
        match word {
            "const" | "let" | "var" => {
                loop {
                    let target = self.pattern()?;
                    self.annotation()?;
                    let value = if self.sign("=")? { self.expr()? } else { Expr::Undefined };
                    out.push(Stmt::Let(target, value));
                    if !self.sign(",")? {
                        break;
                    }
                }
                self.end_of_statement()
            }
            "return" => {
                let line = self.space()?;
                let empty = line || self.rest().is_empty() || self.rest().starts_with([';', '}']);
                out.push(Stmt::Return(if empty { Expr::Undefined } else { self.expr()? }));
                self.end_of_statement()
            }
            "if" => {
                self.need("(")?;
                let test = self.expr()?;
                self.need(")")?;
                let yes = self.body()?;
                let no = if self.word("else")? { self.body()? } else { vec![] };
                out.push(Stmt::If(test, yes, no));
                Ok(())
            }
            "for" => {
                self.need("(")?;
                if !["const", "let", "var"].contains(&self.peek_word()?) {
                    return self.fail("this kind of loop");
                }
                self.name()?;
                let target = self.pattern()?;
                let keys = match self.peek_word()? {
                    "of" => false,
                    "in" => true,
                    _ => return self.fail("this kind of loop"),
                };
                self.name()?;
                let list = self.expr()?;
                self.need(")")?;
                out.push(Stmt::For(target, list, self.body()?, keys));
                Ok(())
            }
            "throw" => {
                self.expr()?;
                out.push(Stmt::Throw(start));
                self.end_of_statement()
            }
            "function" => self.function(out),
            "async" if self.peek_word()? == "function" => {
                self.name()?;
                self.function(out)
            }
            "import" if top && !matches!(self.peek()?, Some('(' | '.')) => self.import(out, start),
            "export" if top => self.export(out, start),
            "type" | "interface" | "declare" if self.ts && !self.peek_word()?.is_empty() => self.declaration(word),
            "class" | "while" | "do" | "switch" | "try" | "enum" | "namespace" | "break" | "continue" => {
                self.at = start;
                self.fail(format!("\"{word}\""))
            }
            _ => {
                self.at = start;
                let value = self.expr()?;
                out.push(Stmt::Expr(value));
                self.end_of_statement()
            }
        }
    }

    fn declaration(&mut self, kind: &str) -> Result<()> {
        self.name()?;
        if kind == "declare" {
            return self.fail("\"declare\"");
        }
        self.space()?;
        if self.rest().starts_with('<') {
            self.balanced()?;
        }
        if kind == "type" {
            self.need("=")?;
            self.skip_type()?;
            return self.end_of_statement();
        }
        if self.word("extends")? {
            self.skip_type()?;
            while self.sign(",")? {
                self.skip_type()?;
            }
        }
        self.balanced()
    }

    fn function(&mut self, out: &mut Vec<Stmt>) -> Result<()> {
        let name = self.name()?;
        let func = self.function_rest()?;
        out.push(Stmt::Func(name, func));
        Ok(())
    }

    fn function_rest(&mut self) -> Result<Rc<Func>> {
        self.space()?;
        if self.ts && self.rest().starts_with('<') {
            self.balanced()?;
        }
        let params = self.params()?;
        self.annotation()?;
        Ok(Rc::new(Func { params, body: self.block()? }))
    }

    fn params(&mut self) -> Result<Vec<Pattern>> {
        self.need("(")?;
        let mut out = vec![];
        while !self.sign(")")? {
            let rest = self.sign("...")?;
            let mut p = self.pattern()?;
            self.annotation()?;
            if self.sign("=")? {
                p = Pattern::Default(p.into(), self.expr()?);
            }
            out.push(if rest { Pattern::Rest(p.into()) } else { p });
            if !self.sign(",")? && self.peek()? != Some(')') {
                return self.fail("expected \")\"");
            }
        }
        Ok(out)
    }

    fn pattern(&mut self) -> Result<Pattern> {
        self.deeper(|p| {
            let with_default = |p: &mut Self, target: Pattern| Ok(if p.sign("=")? { Pattern::Default(target.into(), p.expr()?) } else { target });
            if p.sign("[")? {
                let mut out = vec![];
                while !p.sign("]")? {
                    if p.sign(",")? {
                        out.push(None);
                        continue;
                    }
                    let rest = p.sign("...")?;
                    let target = p.pattern()?;
                    out.push(Some(if rest { Pattern::Rest(target.into()) } else { with_default(p, target)? }));
                    if !p.sign(",")? && p.peek()? != Some(']') {
                        return p.fail("expected \"]\"");
                    }
                }
                return Ok(Pattern::Array(out));
            }
            if !p.sign("{")? {
                return Ok(Pattern::Name(p.name()?));
            }
            let (mut out, mut rest) = (vec![], None);
            while !p.sign("}")? {
                if p.sign("...")? {
                    rest = Some(p.name()?);
                } else {
                    let (key, plain) = p.key()?;
                    let target = match plain {
                        _ if p.sign(":")? => p.pattern()?,
                        Some(name) => Pattern::Name(name),
                        None => return p.fail("expected \":\""),
                    };
                    let target = with_default(p, target)?;
                    out.push((key, target));
                }
                if !p.sign(",")? && p.peek()? != Some('}') {
                    return p.fail("expected \"}\"");
                }
            }
            Ok(Pattern::Object(out, rest))
        })
    }

    /// Names in the brackets of `import` and `export`: the first and the second one.
    fn list(&mut self) -> Result<Vec<(Name, Name)>> {
        self.need("{")?;
        let mut out = vec![];
        while !self.sign("}")? {
            let mut skip = false;
            if self.ts && self.peek_word()? == "type" {
                let at = self.at;
                self.name()?;
                skip = !matches!(self.peek_word()?, "" | "as");
                if !skip {
                    self.at = at;
                }
            }
            let one = |p: &mut Self| if matches!(p.peek()?, Some('"' | '\'')) { p.string() } else { p.name() };
            let a = one(self)?;
            let b = if self.word("as")? { one(self)? } else { a.clone() };
            if !skip {
                out.push((a, b));
            }
            if !self.sign(",")? && self.peek()? != Some('}') {
                return self.fail("expected \"}\"");
            }
        }
        Ok(out)
    }

    /// `from "…" with { … }`
    fn from(&mut self) -> Result<Name> {
        if !self.word("from")? {
            return self.fail("expected \"from\"");
        }
        let name = self.string()?;
        if self.word("with")? || self.word("assert")? {
            self.balanced()?;
        }
        self.end_of_statement()?;
        Ok(name)
    }

    fn import(&mut self, out: &mut Vec<Stmt>, at: Pos) -> Result<()> {
        self.modern = true;
        if matches!(self.peek()?, Some('"' | '\'')) {
            self.string()?;
            return self.end_of_statement();
        }
        if self.ts && self.peek_word()? == "type" {
            let back = self.at;
            self.name()?;
            if !matches!(self.peek_word()?, "from" | "") || matches!(self.peek()?, Some('{' | '*')) {
                if self.sign("*")? {
                    self.word("as")?;
                }
                if self.peek()? == Some('{') { drop(self.list()?) } else { drop(self.name()?) }
                return self.from().map(drop);
            }
            self.at = back;
        }
        let mut names = vec![];
        loop {
            match self.peek()? {
                Some('{') => names.extend(self.list()?),
                Some('*') => {
                    self.at += 1;
                    if !self.word("as")? {
                        return self.fail("expected \"as\"");
                    }
                    names.push(("*".into(), self.name()?));
                }
                _ => names.push(("default".into(), self.name()?)),
            }
            if !self.sign(",")? {
                break;
            }
        }
        out.push(Stmt::Import(names, self.from()?, at));
        Ok(())
    }

    fn export(&mut self, out: &mut Vec<Stmt>, at: Pos) -> Result<()> {
        self.modern = true;
        if self.sign("=")? {
            // `export = value` of TypeScript
            out.push(Stmt::ExportDefault(self.expr()?));
            return self.end_of_statement();
        }
        if self.sign("*")? {
            let name = if self.word("as")? { Some(self.name()?) } else { None };
            let from = self.from()?;
            out.push(match name {
                Some(n) => Stmt::Export(vec![("*".into(), n)], Some(from), at),
                None => Stmt::ExportAll(from, at),
            });
            return Ok(());
        }
        if self.peek()? == Some('{') {
            let names = self.list()?;
            let from = if self.peek_word()? == "from" { Some(self.from()?) } else { None };
            out.push(Stmt::Export(names, from, at));
            return Ok(());
        }
        if self.word("default")? {
            if self.ts && self.peek_word()? == "interface" {
                self.name()?;
                return self.declaration("interface");
            }
            let value = self.expr()?;
            if let Expr::Func(f) = &value
                && self.src[at..].contains("function")
            {
                out.push(Stmt::ExportDefault(Expr::Func(f.clone())));
                return Ok(());
            }
            out.push(Stmt::ExportDefault(value));
            return self.end_of_statement();
        }
        if self.ts && self.peek_word()? == "type" {
            let back = self.at;
            self.name()?;
            if self.peek()? == Some('{') {
                self.list()?;
                if self.peek_word()? == "from" {
                    self.from()?;
                }
                return Ok(());
            }
            self.at = back;
        }
        let from = out.len();
        self.statement(out, false)?;
        let mut names = vec![];
        for s in &out[from..] {
            match s {
                Stmt::Let(p, _) => names_of(p, &mut names),
                Stmt::Func(n, _) => names.push(n.clone()),
                _ => return self.fail("this kind of export"),
            }
        }
        out.push(Stmt::Export(names.into_iter().map(|n| (n.clone(), n)).collect(), None, at));
        Ok(())
    }

    // Values.

    pub fn expr(&mut self) -> Result<Expr> {
        self.deeper(Self::assignment)
    }

    fn arrow(&mut self) -> Result<Option<Expr>> {
        let from = self.at;
        let _ = self.word("async")? && !self.space()?;
        let params = match self.peek()? {
            Some('(') => match self.attempt(|p| {
                let params = p.params()?;
                p.annotation()?;
                p.space()?;
                Ok(p.rest().starts_with("=>").then_some(params))
            }) {
                Some(p) => p,
                None => {
                    self.at = from;
                    return Ok(None);
                }
            },
            Some(c) if is_start(c) => {
                let name = self.name()?;
                self.space()?;
                if !self.rest().starts_with("=>") {
                    self.at = from;
                    return Ok(None);
                }
                vec![Pattern::Name(name)]
            }
            _ => {
                self.at = from;
                return Ok(None);
            }
        };
        self.need("=>")?;
        let body = if self.peek()? == Some('{') { self.block()? } else { vec![Stmt::Return(self.expr()?)] };
        Ok(Some(Expr::Func(Rc::new(Func { params, body }))))
    }

    fn assignment(&mut self) -> Result<Expr> {
        if let Some(f) = self.arrow()? {
            return Ok(f);
        }
        let left = self.binary(1)?;
        self.space()?;
        let at = self.at;
        let r = self.rest();
        if r.starts_with('?') && !r.starts_with("??") {
            self.at += 1;
            let yes = self.expr()?;
            self.need(":")?;
            return Ok(Expr::Cond(left.into(), yes.into(), self.expr()?.into()));
        }
        for op in ["&&=", "||=", "??=", "+=", "-=", "*=", "/=", "="] {
            if r.starts_with(op) && !(op == "=" && (r.starts_with("==") || r.starts_with("=>"))) {
                if !matches!(left, Expr::Name(..) | Expr::Member(..)) {
                    return self.fail("this kind of assignment");
                }
                self.at += op.len();
                return Ok(Expr::Assign(left.into(), op.trim_end_matches('='), self.expr()?.into(), at));
            }
        }
        Ok(left)
    }

    fn binary(&mut self, least: u8) -> Result<Expr> {
        let mut left = self.unary()?;
        for _ in 0..MAX_CHAIN {
            let line = self.space()?;
            let at = self.at;
            let word = self.peek_word()?;
            if self.ts && !line && (word == "as" || word == "satisfies") {
                self.name()?;
                self.skip_type()?;
                continue;
            }
            let found = match word {
                "in" | "instanceof" => return self.fail(format!("\"{word}\"")),
                _ => BINARY.iter().find(|(op, _)| self.rest().starts_with(op)),
            };
            let Some((op, strength)) = found.filter(|f| f.1 >= least) else { return Ok(left) };
            self.at += op.len();
            // `**` starts with the last one.
            let right = self.deeper(|p| p.binary(if *op == "**" { *strength } else { strength + 1 }))?;
            left = Expr::Binary(op, left.into(), right.into(), at);
        }
        self.fail("too many operators")
    }

    fn unary(&mut self) -> Result<Expr> {
        self.space()?;
        let r = self.rest();
        if r.starts_with("++") || r.starts_with("--") {
            return self.fail("this operator");
        }
        for op in ["!", "-", "+"] {
            if r.starts_with(op) {
                self.at += 1;
                return Ok(Expr::Unary(op, self.deeper(Self::unary)?.into()));
            }
        }
        for op in ["typeof", "void", "await", "delete"] {
            if self.word(op)? {
                if op == "delete" {
                    return self.fail("\"delete\"");
                }
                let value = self.deeper(Self::unary)?;
                return Ok(if op == "await" { value } else { Expr::Unary(op, value.into()) });
            }
        }
        self.postfix()
    }

    fn items(&mut self, close: &str) -> Result<Vec<Item>> {
        let mut out = vec![];
        while !self.sign(close)? {
            if close == "]" && self.sign(",")? {
                out.push(Item::One(Expr::Undefined));
                continue;
            }
            out.push(if self.sign("...")? { Item::Spread(self.expr()?) } else { Item::One(self.expr()?) });
            if !self.sign(",")? {
                self.need(close)?;
                break;
            }
        }
        Ok(out)
    }

    fn postfix(&mut self) -> Result<Expr> {
        let mut value = self.primary()?;
        let mut optional = false;
        for _ in 0..MAX_CHAIN {
            let line = self.space()?;
            let at = self.at;
            let r = self.rest();
            let maybe = r.starts_with("?.") && !r[2..].starts_with(|c: char| c.is_ascii_digit());
            if maybe {
                self.at += 2;
                optional = true;
            }
            let r = self.rest();
            if r.starts_with('(') {
                self.at += 1;
                value = Expr::Call(value.into(), self.items(")")?, maybe, at);
            } else if r.starts_with('[') {
                self.at += 1;
                let key = self.expr()?;
                self.need("]")?;
                value = Expr::Member(value.into(), key.into(), maybe, at);
            } else if maybe || r.starts_with('.') && !r.starts_with("..") {
                self.at += !maybe as usize;
                value = Expr::Member(value.into(), Expr::Str(self.name()?).into(), maybe, at);
            } else if r.starts_with('`') {
                value = Expr::Tagged(value.into(), self.template()?.into(), at);
            } else if self.ts && !line && r.starts_with('!') && !r.starts_with("!=") {
                self.at += 1;
            } else if self.ts && r.starts_with('<') && {
                self.attempt(|p| {
                    p.balanced()?;
                    Ok(p.rest().starts_with('(').then_some(()))
                })
                .is_some()
            } {
            } else if r.starts_with("++") || r.starts_with("--") {
                return self.fail("this operator");
            } else {
                return Ok(if optional { Expr::Chain(value.into()) } else { value });
            }
        }
        self.fail("too many calls")
    }

    /// Name of a property, and the same as a plain name.
    fn key(&mut self) -> Result<(Expr, Option<Name>)> {
        Ok(match self.peek()? {
            Some('"' | '\'') => (Expr::Str(self.string()?), None),
            Some('[') => {
                self.at += 1;
                let key = self.expr()?;
                self.need("]")?;
                (key, None)
            }
            Some(c) if c.is_ascii_digit() => (self.number()?, None),
            _ => {
                let name = self.name()?;
                (Expr::Str(name.clone()), Some(name))
            }
        })
    }

    fn object(&mut self) -> Result<Expr> {
        let mut out = vec![];
        while !self.sign("}")? {
            if self.sign("...")? {
                out.push(Prop::Spread(self.expr()?));
            } else {
                let at = self.at;
                let (mut key, mut plain) = self.key()?;
                if plain.as_deref() == Some("async") && !matches!(self.peek()?, Some(',' | '}' | ':' | '(')) {
                    (key, plain) = self.key()?;
                }
                if matches!(plain.as_deref(), Some("get" | "set")) && !matches!(self.peek()?, Some(',' | '}' | ':' | '(')) {
                    return self.fail("a getter or setter");
                }
                let value = match (self.peek()?, plain) {
                    (Some('('), _) => Expr::Func(self.function_rest()?),
                    (Some(':'), _) => {
                        self.at += 1;
                        self.expr()?
                    }
                    (_, Some(name)) => Expr::Name(name, at),
                    _ => return self.fail("expected \":\""),
                };
                out.push(Prop::Pair(key, value));
            }
            if !self.sign(",")? {
                self.need("}")?;
                break;
            }
        }
        Ok(Expr::Object(out))
    }

    fn primary(&mut self) -> Result<Expr> {
        let Some(c) = self.peek()? else { return self.fail("a value is missing") };
        match c {
            '"' | '\'' => return Ok(Expr::Str(self.string()?)),
            '`' => return self.template(),
            '/' => return self.regex(),
            '0'..='9' | '.' => return self.number(),
            '[' => {
                self.at += 1;
                return Ok(Expr::Array(self.items("]")?));
            }
            '{' => {
                self.at += 1;
                return self.object();
            }
            '(' => {
                self.at += 1;
                let value = self.expr()?;
                self.need(")")?;
                return Ok(value);
            }
            _ => {}
        }
        let at = self.at;
        let word = self.peek_word()?;
        self.at += word.len();
        Ok(match word {
            "" => return self.fail("unexpected code"),
            "null" => Expr::Null,
            "undefined" => Expr::Undefined,
            "true" => Expr::Bool(true),
            "false" => Expr::Bool(false),
            "NaN" => Expr::Num(f64::NAN),
            "Infinity" => Expr::Num(f64::INFINITY),
            "function" => {
                if !self.peek_word()?.is_empty() {
                    self.name()?;
                }
                Expr::Func(self.function_rest()?)
            }
            "async" if self.word("function")? => {
                if !self.peek_word()?.is_empty() {
                    self.name()?;
                }
                Expr::Func(self.function_rest()?)
            }
            "import" if self.sign(".")? => {
                if !self.word("meta")? {
                    return self.fail("this kind of import");
                }
                self.modern = true;
                Expr::Meta
            }
            "new" => {
                let mut target = Expr::Name(self.name()?, at);
                while self.sign(".")? {
                    target = Expr::Member(target.into(), Expr::Str(self.name()?).into(), false, at);
                }
                self.space()?;
                if self.ts && self.rest().starts_with('<') {
                    self.balanced()?;
                }
                let args = if self.sign("(")? { self.items(")")? } else { vec![] };
                Expr::New(target.into(), args, at)
            }
            "class" | "this" | "super" | "yield" | "function*" => {
                self.at = at;
                return self.fail(format!("\"{word}\""));
            }
            _ => Expr::Name(word.into(), at),
        })
    }
}

/// Names that a pattern gives values to.
fn names_of(p: &Pattern, out: &mut Vec<Name>) {
    match p {
        Pattern::Name(n) => out.push(n.clone()),
        Pattern::Object(list, rest) => {
            list.iter().for_each(|(_, p)| names_of(p, out));
            out.extend(rest.clone());
        }
        Pattern::Array(list) => list.iter().flatten().for_each(|p| names_of(p, out)),
        Pattern::Default(p, _) | Pattern::Rest(p) => names_of(p, out),
    }
}
