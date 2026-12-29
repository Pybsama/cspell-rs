//! Turns the compressed word lists into one static hash table that needs no start-up work.
use std::collections::BTreeMap;
use std::{env, fs, path::PathBuf};

fn hash(s: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in s {
        h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    h ^ (h >> 29)
}

fn read(name: &str) -> String {
    println!("cargo:rerun-if-changed=assets/{name}");
    let raw = fs::read(PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap()).join("assets").join(name)).unwrap();
    String::from_utf8(zstd::decode_all(&raw[..]).unwrap()).unwrap()
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());

    let text = read("words.zst");
    let mut dicts: Vec<&str> = vec![];
    // word -> [dictionaries with the exact word, dictionaries with the case-insensitive `~word`]
    let mut words: BTreeMap<&str, [u128; 2]> = BTreeMap::new();
    for line in text.lines().filter(|l| !l.is_empty()) {
        if let Some(name) = line.strip_prefix("@@") {
            dicts.push(name);
            continue;
        }
        let bit = 1u128 << (dicts.len() - 1);
        let (word, slot) = line.strip_prefix('~').map_or((line, 0), |w| (w, 1));
        words.entry(word).or_default()[slot] |= bit;
    }
    assert!(dicts.len() <= 128);
    let mut masks: BTreeMap<[u128; 2], u16> = BTreeMap::new();
    let mut mask_list = vec![];
    let mut records: Vec<u8> = vec![];
    let mut longest = 0;
    let size = (words.len() * 3 / 2).next_power_of_two();
    let mut table = vec![u32::MAX; size];
    for (word, mask) in &words {
        let id = *masks.entry(*mask).or_insert_with(|| {
            mask_list.push(*mask);
            (mask_list.len() - 1) as u16
        });
        let bytes = word.as_bytes();
        assert!(bytes.len() < 256 && records.len() < (1 << 24));
        let h = hash(bytes);
        let mut i = h as usize & (size - 1);
        while table[i] != u32::MAX {
            i = (i + 1) & (size - 1);
        }
        table[i] = records.len() as u32 | ((h >> 56) as u32) << 24;
        longest = longest.max(bytes.len());
        records.push(bytes.len() as u8);
        records.extend(id.to_le_bytes());
        records.extend(bytes);
    }
    fs::write(out.join("words.table"), table.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>()).unwrap();
    fs::write(out.join("words.records"), &records).unwrap();
    let mask_bytes: Vec<u8> = mask_list.iter().flatten().flat_map(|v| v.to_le_bytes()).collect();
    fs::write(out.join("words.masks"), mask_bytes).unwrap();

    let text = read("suggestions.zst");
    let mut sugs: Vec<(&str, Vec<(&str, &str)>)> = vec![];
    for line in text.lines().filter(|l| !l.is_empty()) {
        match line.strip_prefix("@@") {
            Some(name) => sugs.push((name, vec![])),
            None => sugs.last_mut().unwrap().1.push(line.split_once('\t').unwrap()),
        }
    }
    let mut blob = String::new();
    let mut offsets: Vec<u8> = vec![];
    let mut rows = 0;
    let mut code = format!("pub static DICT_NAMES: [&str; {}] = {dicts:?};\n", dicts.len());
    code += &format!("/// Bytes in the longest word.\npub const LONGEST: usize = {longest};\n");
    code += "pub static SUGGESTION_DICTS: &[(&str, usize, usize)] = &[";
    for (name, list) in &mut sugs {
        list.sort();
        code += &format!("({name:?}, {rows}, {}),", rows + list.len());
        rows += list.len();
        for (word, sug) in list {
            offsets.extend((blob.len() as u32).to_le_bytes());
            blob += &format!("{word}\t{sug}\n");
        }
    }
    offsets.extend((blob.len() as u32).to_le_bytes());
    code += "];\n";
    fs::write(out.join("suggestions.blob"), blob).unwrap();
    fs::write(out.join("suggestions.offsets"), offsets).unwrap();
    fs::write(out.join("bundled.rs"), code).unwrap();
}
