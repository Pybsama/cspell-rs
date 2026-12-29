//! Unicode classes and string helpers that follow JavaScript semantics.
use std::borrow::Cow;
use std::sync::LazyLock;
use unicode_normalization::{UnicodeNormalization, is_nfc_quick, is_nfd_quick, IsNormalized};

pub const L: u8 = 1; // \p{L}
pub const M: u8 = 2; // \p{M}
pub const LU: u8 = 4; // \p{Lu}
pub const LL: u8 = 8; // \p{Ll}
pub const CJK: u8 = 16; // Hiragana, Katakana, Han, Hangul
pub const WORD: u8 = 32; // \w

static BMP: LazyLock<(Box<[u8]>, Vec<(u32, u32, u8)>)> = LazyLock::new(|| {
    let mut table = vec![0u8; 0x10000].into_boxed_slice();
    let mut astral = vec![];
    let classes = [
        (r"\p{L}", L),
        (r"\p{M}", M),
        (r"\p{Lu}", LU),
        (r"\p{Ll}", LL),
        (r"[\p{sc=Hiragana}\p{sc=Han}\p{sc=Katakana}\x{30A0}-\x{30FF}\p{sc=Hangul}]", CJK),
        (r"[0-9A-Za-z_]", WORD),
    ];
    for (pattern, bit) in classes {
        let hir = regex_syntax::parse(pattern).unwrap();
        let regex_syntax::hir::HirKind::Class(regex_syntax::hir::Class::Unicode(class)) = hir.kind() else { unreachable!() };
        for r in class.ranges() {
            let (a, b) = (r.start() as u32, r.end() as u32);
            for c in a..=b.min(0xffff) {
                table[c as usize] |= bit;
            }
            if b > 0xffff {
                astral.push((a.max(0x10000), b, bit));
            }
        }
    }
    (table, astral)
});

const ASCII: [u8; 128] = {
    let mut t = [0u8; 128];
    let mut i = 0;
    while i < 128 {
        let c = i as u8;
        t[i] = if c.is_ascii_uppercase() {
            L | LU | WORD
        } else if c.is_ascii_lowercase() {
            L | LL | WORD
        } else if c.is_ascii_digit() || c == b'_' {
            WORD
        } else {
            0
        };
        i += 1;
    }
    t
};

#[inline]
pub fn class(c: char) -> u8 {
    let c = c as u32;
    if c < 128 {
        return ASCII[c as usize];
    }
    if c < 0x10000 {
        return BMP.0[c as usize];
    }
    BMP.1.iter().filter(|r| r.0 <= c && c <= r.1).fold(0, |a, r| a | r.2)
}

#[inline]
pub fn is(c: char, mask: u8) -> bool {
    class(c) & mask != 0
}

pub fn char_at(s: &str, i: usize) -> Option<char> {
    s[i..].chars().next()
}

pub fn char_before(s: &str, i: usize) -> Option<char> {
    s[..i].chars().next_back()
}

/// `String.length`
#[inline]
pub fn len16(s: &str) -> usize {
    if s.is_ascii() { s.len() } else { s.chars().map(char::len_utf16).sum() }
}

pub fn lower(s: &str) -> Cow<'_, str> {
    if s.bytes().all(|b| b < 128 && !b.is_ascii_uppercase()) {
        return Cow::Borrowed(s);
    }
    Cow::Owned(if s.is_ascii() { s.to_ascii_lowercase() } else { s.to_lowercase() })
}

pub type Lang = icu_locale_core::LanguageIdentifier;

/// First valid locale of a list such as `tr_TR,en`, if it has its own rules for upper and lower case.
pub fn case_locale(list: &str) -> Option<Lang> {
    let first = list.split(|c: char| c.is_whitespace() || matches!(c, '|' | ';' | ',')).filter(|s| !s.is_empty()).find_map(|s| {
        let s = s.replace('_', "-");
        let joined = matches!(s.len(), 4 | 8) && s.bytes().all(|b| b.is_ascii_alphabetic());
        let s = match s.len() {
            4 if joined => format!("{}-{}", &s[..2], &s[2..]),
            8 if joined => format!("{}-{}-{}", &s[..2], &s[2..6], &s[6..]),
            _ => s,
        };
        s.parse::<icu_locale_core::Locale>().ok()
    })?;
    ["tr", "az", "lt", "el", "hy"].contains(&first.id.language.as_str()).then_some(first.id)
}

pub fn lower_in<'a>(s: &'a str, locale: Option<&Lang>) -> Cow<'a, str> {
    match locale {
        None => lower(s),
        Some(l) => icu_casemap::CaseMapper::new().lowercase_to_string(s, l),
    }
}

pub fn upper_in(s: &str, locale: Option<&Lang>) -> String {
    match locale {
        None => s.to_uppercase(),
        Some(l) => icu_casemap::CaseMapper::new().uppercase_to_string(s, l).into_owned(),
    }
}

pub fn nfc(s: &str) -> Cow<'_, str> {
    if s.is_ascii() || is_nfc_quick(s.chars()) == IsNormalized::Yes {
        return Cow::Borrowed(s);
    }
    Cow::Owned(s.nfc().collect())
}

pub fn nfd(s: &str) -> Cow<'_, str> {
    if s.is_ascii() || is_nfd_quick(s.chars()) == IsNormalized::Yes {
        return Cow::Borrowed(s);
    }
    Cow::Owned(s.nfd().collect())
}

pub fn remove_accents(s: &str) -> String {
    s.nfd().filter(|c| !is(*c, M)).collect()
}

/// `/^(?:\p{Lu}\p{M}?)+$/u`
pub fn is_all_upper(s: &str) -> bool {
    let mut prev_upper = false;
    for c in s.chars() {
        let k = class(c);
        if k & LU != 0 {
            prev_upper = true;
        } else if k & M != 0 && prev_upper {
            prev_upper = false;
        } else {
            return false;
        }
    }
    !s.is_empty()
}

/// `/^\p{Lu}\p{M}?\p{Ll}+$/u`
pub fn is_first_upper(s: &str) -> bool {
    let mut it = s.chars().peekable();
    if !it.next().is_some_and(|c| is(c, LU)) {
        return false;
    }
    it.next_if(|c| is(*c, M));
    it.peek().is_some() && it.all(|c| is(c, LL))
}

/// JavaScript white space, as used by `\s` and `trim`.
pub fn is_js_space(c: char) -> bool {
    matches!(c, '\u{9}'..='\u{d}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

pub fn trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}
