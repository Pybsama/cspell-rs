//! Suggestions for unknown words: the search of `suggestAStar.ts` and `suggestCollector.ts`.
//! Heap order and cost rules are kept as they are, because they decide which suggestions are found.
use crate::trie::Trie;
use crate::uni::{self, len16, lower, nfc, nfd};
use crate::weights::Weights;
use rustc_hash::FxHashMap;
use std::cmp::Ordering;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

const BASE: i32 = 100;
const SWAP: i32 = 75;
const DOUBLE: i32 = 80;
const COMPOUND: i32 = 1;
const SIMILAR: i32 = 1;
const FIRST_LETTER: i32 = 5;
const NONE: u32 = u32::MAX;

/// Letters that look alike.
const GROUPS: [&str; 26] = [
    "ǎàåÄÀAãâáǟặắấĀāăąaäæɐɑαаᾳ", "Bbḃвъь", "ċČčcĉçCÇćĊСсς", "ḎḋDḏḑďđḍd", "ēëÈÊËềéèếệĕeEĒėęěêəɛёЁеʒ", "fḟFﬀ", "ġĠĞǧĝģGgɣ", "ħĦĥḥHhḤȟн",
    "IįïİÎÍīiÌìíîıɪɨїΊΙ", "jJĵ", "ķKkκкќ", "ḷłľļLlĺḶίι", "Mṃṁm", "nņÑNṇňŇñńŋѝий", "ÒOøȭŌōőỏoÖòȱȯóôõöơɔόδо", "PṗpрРρ", "Qq", "řRṛrŕŗѓгя",
    "ṣšȘṢsSŠṡŞŝśșʃΣ", "tțȚťTṭṬṫ", "ÜüûŪưůūűúÛŭÙùuųU", "Vvν", "ŵwWẃẅẁωш", "xXх", "ÿýYŷyÝỳУўу", "ZẓžŽżŻźz",
];

static LOOKS: LazyLock<FxHashMap<char, u32>> = LazyLock::new(|| {
    let mut map = FxHashMap::default();
    let plain = |s: &str| s.chars().filter(|c| !uni::is(*c, uni::M)).collect::<String>();
    for (i, group) in GROUPS.iter().enumerate() {
        let n = plain(&nfc(group));
        let na = plain(&nfd(&n));
        for s in [&n, &n.to_lowercase(), &n.to_uppercase(), &na, &na.to_lowercase(), &na.to_uppercase()] {
            s.chars().for_each(|c| *map.entry(c).or_insert(0) |= 1 << i);
        }
        if i == 0 {
            map.insert('ᾳ', 1);
        }
    }
    map
});

/// Pairing heap with the tie rules of `PairingHeap.ts`.
pub struct Heap<T> {
    /// Value, next sibling and first child.
    items: Vec<(T, u32, u32)>,
    root: u32,
    before: fn(&T, &T) -> bool,
}

impl<T: Copy> Heap<T> {
    pub fn new(before: fn(&T, &T) -> bool) -> Self {
        Heap { items: vec![], root: NONE, before }
    }

    pub fn add(&mut self, v: T) {
        let n = self.items.len() as u32;
        let root = self.root;
        self.items.push((v, NONE, NONE));
        if root == NONE || (self.before)(&v, &self.items[root as usize].0) {
            self.items[n as usize].2 = root;
            self.root = n;
        } else {
            self.items[n as usize].1 = self.items[root as usize].2;
            self.items[root as usize].2 = n;
        }
    }

    fn merge(&mut self, a: u32, b: u32) -> u32 {
        let (top, under) = if (self.before)(&self.items[a as usize].0, &self.items[b as usize].0) { (a, b) } else { (b, a) };
        self.items[under as usize].1 = self.items[top as usize].2;
        self.items[top as usize].1 = NONE;
        self.items[top as usize].2 = under;
        top
    }

    pub fn pop(&mut self) -> Option<T> {
        if self.root == NONE {
            return None;
        }
        let (value, _, mut n) = self.items[self.root as usize];
        let mut pairs = vec![];
        while n != NONE {
            let second = self.items[n as usize].1;
            if second == NONE {
                pairs.push(n);
                break;
            }
            let rest = self.items[second as usize].1;
            let m = self.merge(n, second);
            pairs.push(m);
            n = rest;
        }
        let last = pairs.pop().unwrap_or(NONE);
        self.root = pairs.into_iter().rev().fold(last, |acc, m| self.merge(m, acc));
        Some(value)
    }
}

/// A place in the search: how much of the word is used, and where that led in the dictionary.
#[derive(Clone, Copy)]
struct Step {
    node: u32,
    used: usize,
    cost: i32,
    text: [Option<char>; 2],
    prev: u32,
    costs: u32,
}

/// `comparePath`
fn step_before(a: &(u32, usize, i32), b: &(u32, usize, i32)) -> bool {
    a.2 as f64 / (a.1 + 1) as f64 - b.2 as f64 / (b.1 + 1) as f64 + (b.1 as f64 - a.1 as f64) <= 0.0
}

/// A word that is close to another one.
#[derive(Clone)]
pub struct Found {
    pub word: String,
    pub cost: f64,
    pub preferred: bool,
}

pub struct Options {
    pub count: usize,
    pub changes: f64,
    pub timeout: Duration,
    /// Also returns every word that is as good as the last one.
    pub ties: bool,
}

/// Keeps the best suggestions of all dictionaries.
pub struct Collector<'a> {
    word: &'a str,
    count: usize,
    /// Number of words to keep; more when the costs are not final.
    hold: usize,
    weights: Option<&'a Weights>,
    ties: bool,
    changes: f64,
    max_cost: f64,
    deadline: Instant,
    found: Vec<Found>,
    index: FxHashMap<String, usize>,
    accept: &'a dyn Fn(&str) -> bool,
    collator: icu_collator::CollatorBorrowed<'static>,
}

impl<'a> Collector<'a> {
    pub fn new(word: &'a str, o: &Options, accept: &'a dyn Fn(&str) -> bool, weights: Option<&'a Weights>) -> Self {
        let collator = icu_collator::Collator::try_new(icu_locale_core::locale!("en").into(), Default::default()).expect("collation data");
        let max_cost = BASE as f64 * (len16(word) as f64 * 0.515).min(o.changes);
        Collector { word, count: o.count, hold: o.count * if weights.is_some() { 2 } else { 1 }, weights, ties: o.ties, changes: o.changes, max_cost, deadline: Instant::now() + o.timeout, found: vec![], index: Default::default(), accept, collator }
    }

    pub fn word(&self) -> &'a str {
        self.word
    }

    fn order(&self, a: &Found, b: &Found) -> Ordering {
        (b.preferred.cmp(&a.preferred)).then(a.cost.total_cmp(&b.cost)).then_with(|| len16(&a.word).cmp(&len16(&b.word))).then_with(|| self.collator.compare(&a.word, &b.word))
    }

    fn sorted(&self) -> Vec<Found> {
        let mut list = self.found.clone();
        list.sort_by(|a, b| self.order(a, b));
        list
    }

    pub fn add(&mut self, word: String, cost: i32, preferred: bool) {
        // Short words make poor suggestions.
        let extra = if preferred { 0 } else { word.split(' ').map(|w| [0, 50, 25, 5].get(len16(w)).copied().unwrap_or(0) + 5).sum::<i32>() - 5 };
        let cost = (cost + extra) as f64;
        if cost > self.max_cost || !(self.accept)(&word) {
            return;
        }
        if let Some(i) = self.index.get(&word) {
            let known = &mut self.found[*i];
            known.cost = known.cost.min(cost);
            known.preferred |= preferred;
            return;
        }
        self.index.insert(word.clone(), self.found.len());
        self.found.push(Found { word, cost, preferred });
        if cost < self.max_cost && self.found.len() > self.hold {
            self.drop_worst();
        }
    }

    fn drop_worst(&mut self) {
        if self.found.len() < 2 || self.count == 0 {
            self.found.clear();
            self.index.clear();
            return;
        }
        let sorted = self.sorted();
        let max = sorted[self.hold - 1].cost;
        self.max_cost = max;
        let end = (self.hold - 1..sorted.len()).find(|i| sorted[*i].cost > max).unwrap_or(sorted.len());
        for f in &sorted[end..] {
            self.index.remove(&f.word);
        }
        self.found.retain(|f| self.index.contains_key(&f.word));
        for (i, f) in self.found.iter().enumerate() {
            *self.index.get_mut(&f.word).unwrap() = i;
        }
    }

    /// The best words first.
    pub fn finish(mut self) -> Vec<Found> {
        let limit = self.weights.map_or(f64::INFINITY, |_| self.changes * BASE as f64 - 1.0);
        if let Some(w) = self.weights {
            let from = nfd(self.word);
            self.found.iter_mut().filter(|f| !f.preferred).for_each(|f| f.cost = w.distance(&from, &nfd(&f.word)));
        }
        let mut list = self.sorted();
        let end = list.len().min(self.count);
        if end == 0 {
            return vec![];
        }
        let max = list[end - 1].cost.min(limit);
        let end = if self.ties { list.len() } else { end };
        let end = (1..end).find(|i| list[*i].cost > max).unwrap_or(end);
        list.truncate(end);
        list
    }

    /// Adds the words of a dictionary that are close to the word.
    pub fn search(&mut self, trie: &Trie, ignore_case: bool) {
        let word = nfc(self.word).into_owned();
        let lc = lower(&word).into_owned();
        self.search_form(trie, &word, ignore_case);
        if lc != word {
            self.search_form(trie, &lc, ignore_case);
        }
    }

    fn search_form(&mut self, trie: &Trie, word: &str, ignore_case: bool) {
        if Instant::now() > self.deadline {
            return;
        }
        let letters: Vec<char> = word.chars().collect();
        let mut s = Search {
            trie,
            stride: letters.len() + 1,
            limit: BASE as f64 * (letters.len() as f64 * 0.5).min(self.changes),
            letters,
            steps: vec![],
            heap: Heap::new(step_before),
            costs: vec![],
            next_costs: FxHashMap::default(),
        };
        let mut emitted: FxHashMap<String, i32> = FxHashMap::default();
        for root in [Some(0), trie.loose().filter(|_| ignore_case)].into_iter().flatten() {
            let costs = s.new_costs();
            s.push(Step { node: root, used: 0, cost: 0, text: [None; 2], prev: NONE, costs });
        }
        let (mut generated, mut seen, mut seen_limit, mut min_generated) = (0, 0, 1000, 1);
        while let Some((id, ..)) = s.heap.pop() {
            seen += 1;
            if seen > seen_limit {
                seen_limit += 1000;
                if generated < min_generated || Instant::now() > self.deadline {
                    break;
                }
                min_generated += generated;
            }
            let step = s.steps[id as usize];
            if step.cost as f64 > s.limit {
                continue;
            }
            let end = step.used == s.letters.len() && trie.eow(step.node);
            s.follow(id, step, ignore_case);
            if !end {
                continue;
            }
            generated += 1;
            let word = s.word(id);
            if emitted.get(&word).is_some_and(|c| *c <= step.cost) {
                continue;
            }
            if !trie.is_forbidden(&word) {
                self.add(word.clone(), step.cost, false);
            }
            emitted.insert(word, step.cost);
            s.limit = s.limit.min(self.max_cost);
        }
    }
}

struct Search<'t> {
    trie: &'t Trie,
    letters: Vec<char>,
    limit: f64,
    steps: Vec<Step>,
    heap: Heap<(u32, usize, i32)>,
    /// Lowest cost for each spelling so far and each position in the word.
    costs: Vec<i32>,
    next_costs: FxHashMap<(u32, char), u32>,
    stride: usize,
}

impl Search<'_> {
    fn new_costs(&mut self) -> u32 {
        self.costs.resize(self.costs.len() + self.stride, i32::MAX);
        (self.costs.len() / self.stride - 1) as u32
    }

    fn push(&mut self, s: Step) {
        self.heap.add((self.steps.len() as u32, s.used, s.cost));
        self.steps.push(s);
    }

    fn word(&self, id: u32) -> String {
        let mut parts: Vec<char> = vec![];
        let mut at = id;
        while at != NONE {
            let s = &self.steps[at as usize];
            parts.extend(s.text.iter().rev().flatten());
            at = s.prev;
        }
        parts.into_iter().rev().collect()
    }

    /// `storePath`; `key` is the spelling used to compare costs.
    fn store(&mut self, prev: (u32, u32), node: u32, used: usize, cost: i32, text: [Option<char>; 2], key: [Option<char>; 2]) {
        if cost as f64 > self.limit {
            return;
        }
        let mut costs = prev.1;
        for c in key.into_iter().flatten() {
            costs = match self.next_costs.get(&(costs, c)) {
                Some(n) => *n,
                None => {
                    let n = self.new_costs();
                    self.next_costs.insert((costs, c), n);
                    n
                }
            };
        }
        let best = &mut self.costs[costs as usize * self.stride + used];
        if *best <= cost {
            return;
        }
        *best = cost;
        self.push(Step { node, used, cost, text, prev: prev.0, costs });
    }

    /// `calcEdges`
    fn follow(&mut self, id: u32, p: Step, ignore_case: bool) {
        let trie = self.trie;
        let from = (id, p.costs);
        let special = |c: char| matches!(c, '!' | '~' | '+' | ':');
        let cost = p.cost + BASE + if p.used == 0 { FIRST_LETTER } else { 0 };
        let one = |c: char| [Some(c), None];
        if let Some(&c) = self.letters.get(p.used) {
            let look = LOOKS.get(&c).copied().unwrap_or(0);
            let same = trie.get(p.node, c);
            if let Some(n) = same {
                self.store(from, n, p.used + 1, p.cost, one(c), one(c));
            }
            let next = self.letters.get(p.used + 1).copied();
            if let Some(n) = same.filter(|_| next == Some(c)) {
                self.store(from, n, p.used + 2, p.cost + DOUBLE, one(c), one(c));
            }
            self.store(from, p.node, p.used + 1, cost, [None; 2], [None; 2]);
            for &(other, n) in trie.children(p.node) {
                if other == c || special(other) {
                    continue;
                }
                let similar = look & LOOKS.get(&other).copied().unwrap_or(0) != 0;
                self.store(from, n, p.used + 1, if similar { p.cost + SIMILAR } else { cost }, one(other), one(other));
            }
            if let Some(next) = next
                && let Some(n) = trie.get(p.node, next).and_then(|n| trie.get(n, c))
            {
                self.store(from, n, p.used + 2, p.cost + SWAP, [Some(next), Some(c)], [Some(next), Some(c)]);
            }
        }
        let joined = p.cost + COMPOUND;
        if let Some(part) = trie.part()
            && joined as f64 <= self.limit
            && trie.get(p.node, '+').is_some()
        {
            if let Some(n) = trie.loose_part().filter(|_| ignore_case) {
                self.store(from, n, p.used, joined, [None; 2], [Some('~'), Some('+')]);
            }
            self.store(from, part, p.used, joined, [None; 2], one('+'));
        }
        if cost as f64 <= self.limit {
            for &(c, n) in trie.children(p.node) {
                if !special(c) {
                    self.store(from, n, p.used, cost, one(c), one(c));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_words() {
        let words = ["receive", "received", "relieve", "deceive", "the", "~cafe", "café", "!relive"];
        let trie = Trie::from_words(words.into_iter());
        let find = |w: &str| {
            let o = Options { count: 3, changes: 3.0, timeout: Duration::from_secs(5), ties: false };
            let mut c = Collector::new(w, &o, &|w| !w.starts_with('~'), None);
            c.search(&trie, true);
            c.finish().into_iter().map(|f| f.word).collect::<Vec<_>>()
        };
        assert_eq!(find("recieve")[0], "receive");
        assert_eq!(find("cafe"), ["cafe", "café"]);
        assert_eq!(find("zzzzzzzz"), [""; 0]);
    }
}
