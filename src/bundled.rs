//! Dictionaries compiled into the binary, see `build.rs`.
use crate::trie::Trie;
use std::borrow::Cow;
use std::sync::OnceLock;

include!(concat!(env!("OUT_DIR"), "/bundled.rs"));

static TABLE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/words.table"));
static RECORDS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/words.records"));
static MASKS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/words.masks"));
static SUG_BLOB: &str = include_str!(concat!(env!("OUT_DIR"), "/suggestions.blob"));
static SUG_OFFSETS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/suggestions.offsets"));

pub static DEFAULT_SETTINGS: &str = include_str!("../assets/default.json");
pub static FILE_TYPES: &str = include_str!("../assets/filetypes.json");

/// Must match `hash` in build.rs.
#[inline]
fn hash(s: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in s {
        h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    h ^ (h >> 29)
}

#[inline]
fn u32_at(data: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(data[i * 4..i * 4 + 4].try_into().unwrap())
}

/// Bit sets of dictionaries holding `word` exactly, and holding it as `~word`.
#[inline]
pub fn lookup(word: &[u8]) -> (u128, u128) {
    if word.len() > LONGEST {
        return (0, 0);
    }
    let mask = TABLE.len() / 4 - 1;
    let h = hash(word);
    let tag = (h >> 56) as u32;
    let mut i = h as usize & mask;
    loop {
        let slot = u32_at(TABLE, i);
        if slot == u32::MAX {
            return (0, 0);
        }
        if slot >> 24 == tag {
            let at = (slot & 0xff_ffff) as usize;
            let len = RECORDS[at] as usize;
            if len == word.len() && &RECORDS[at + 3..at + 3 + len] == word {
                let id = u16::from_le_bytes([RECORDS[at + 1], RECORDS[at + 2]]) as usize * 32;
                let get = |o: usize| u128::from_le_bytes(MASKS[id + o..id + o + 16].try_into().unwrap());
                return (get(0), get(16));
            }
        }
        i = (i + 1) & mask;
    }
}

pub fn dict_bit(name: &str) -> Option<u128> {
    DICT_NAMES.iter().position(|n| *n == name).map(|i| 1 << i)
}

/// Words of one dictionary, for suggestions. Built on first use.
pub fn trie(index: usize) -> &'static Trie {
    static TRIES: [OnceLock<Trie>; 128] = [const { OnceLock::new() }; 128];
    TRIES[index].get_or_init(|| {
        let mut words: Vec<Cow<str>> = vec![];
        let mut at = 0;
        while at < RECORDS.len() {
            let len = RECORDS[at] as usize;
            let id = u16::from_le_bytes([RECORDS[at + 1], RECORDS[at + 2]]) as usize * 32;
            let has = |o: usize| MASKS[id + o + index / 8] >> (index % 8) & 1 == 1;
            let word = std::str::from_utf8(&RECORDS[at + 3..at + 3 + len]).unwrap();
            if has(0) {
                words.push(word.into());
            }
            if has(16) {
                words.push(format!("~{word}").into());
            }
            at += 3 + len;
        }
        words.sort_unstable();
        Trie::from_sorted(words.iter().map(|w| &**w))
    })
}

/// Suggestions of a bundled misspelling list; `None` when the word is not listed.
pub fn suggestions(range: (usize, usize), word: &str) -> Option<Vec<&'static str>> {
    let line = |i: usize| {
        let (a, b) = (u32_at(SUG_OFFSETS, i) as usize, u32_at(SUG_OFFSETS, i + 1) as usize);
        SUG_BLOB[a..b - 1].split_once('\t').unwrap()
    };
    let (mut lo, mut hi) = range;
    while lo < hi {
        let mid = (lo + hi) / 2;
        let (key, value) = line(mid);
        match key.cmp(word) {
            std::cmp::Ordering::Equal => return Some(value.split(", ").filter(|s| !s.is_empty()).collect()),
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
        }
    }
    None
}
