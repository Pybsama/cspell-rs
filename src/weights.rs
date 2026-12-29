//! Edit costs of a language: `mapDictionaryInfoToWeightMap.ts` and `distanceAStarWeighted.ts`.
use crate::jsre::JsRegex;
use crate::settings::expand_letters;
use crate::suggest::Heap;
use crate::uni::{self, Lang, case_locale, len16, nfc, nfd};
use rustc_hash::FxHashMap;
use serde_json::Value;

/// Cost and penalty of each spelling.
type Costs = FxHashMap<Vec<char>, (f64, f64)>;
type Pairs = FxHashMap<Vec<char>, Costs>;

/// `SuggestionCostMapDef`
#[derive(Default)]
struct Rule {
    map: String,
    replace: Option<f64>,
    ins_del: Option<f64>,
    swap: Option<f64>,
    penalty: Option<f64>,
}

#[derive(Default)]
pub struct Weights {
    ins_del: Costs,
    replace: Pairs,
    swap: Pairs,
    /// Number of letters in the longest spelling.
    longest: usize,
    adjustments: Vec<(JsRegex, f64)>,
}

struct EditCosts {
    accent: f64,
    base: f64,
    caps: f64,
    first_letter: f64,
    other: f64,
    convert: f64,
    keyboard: f64,
    map: f64,
    replace: f64,
    letter: f64,
}

fn edit_costs(v: &Value) -> EditCosts {
    let get = |k: &str, n: f64| v[k].as_f64().unwrap_or(n);
    EditCosts {
        accent: get("accentCosts", 1.0),
        base: get("baseCost", 100.0),
        caps: get("capsCosts", 1.0),
        first_letter: get("firstLetterPenalty", 4.0),
        other: get("nonAlphabetCosts", 110.0),
        convert: get("ioConvertCost", 30.0),
        keyboard: get("keyboardCost", 99.0),
        map: get("mapCost", 25.0),
        replace: get("replaceCosts", 75.0),
        letter: get("tryCharCost", 100.0),
    }
}

fn sorted(mut list: Vec<String>) -> Vec<String> {
    list.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    list
}

fn unique(list: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    list.into_iter().for_each(|s| {
        if !out.contains(&s) {
            out.push(s)
        }
    });
    out
}

fn join(letters: &[String]) -> String {
    letters.iter().map(|a| if len16(a) == 1 { a.clone() } else { format!("({a})") }).collect()
}

fn case_forms(letter: &str, locale: Option<&Lang>) -> Vec<String> {
    let cases = |s: &str| [uni::lower_in(s, locale).into_owned(), uni::upper_in(s, locale)];
    let first = unique(std::iter::once(letter.to_owned()).chain(cases(letter)));
    let more: Vec<String> = first.iter().flat_map(|s| cases(s)).collect();
    unique(first.into_iter().chain(more)).into_iter().filter(|s| !s.is_empty()).collect()
}

fn accent_forms(letter: &str) -> Vec<String> {
    unique([letter.to_owned(), nfc(letter).into_owned(), nfd(letter).into_owned()])
}

/// Letters of a map: `a(bc)` is `a` and `bc`.
fn letters(map: &str) -> Vec<String> {
    let mut out = vec![];
    let mut open: Option<String> = None;
    for c in map.chars() {
        match (&mut open, c) {
            (Some(_), ')') => out.extend(open.take()),
            (Some(s), c) => s.push(c),
            (None, '(') => open = Some(String::new()),
            (None, c) => out.push(c.to_string()),
        }
    }
    out
}

fn expand(set: &str) -> Vec<String> {
    unique(expand_letters(set).into_iter().map(|c| c.to_string()))
}

fn caps(set: &str, locale: Option<&Lang>, costs: &EditCosts) -> Rule {
    let map = expand(set).iter().map(|c| join(&sorted(case_forms(c, locale)))).collect::<Vec<_>>().join("|");
    Rule { map, replace: Some(costs.caps), ..Default::default() }
}

fn accented(map: &str, locale: Option<&Lang>, costs: &EditCosts, out: &mut Vec<Rule>) {
    let forms: Vec<Vec<String>> = letters(map).iter().flat_map(|c| case_forms(c, locale)).map(|c| accent_forms(&c)).filter(|f| f.len() > 1).collect();
    let plain = |f: &Vec<String>| unique(f.iter().cloned().chain(f.iter().map(|c| nfd(c).chars().filter(|c| !uni::is(*c, uni::M)).collect())));
    let replace = unique(forms.iter().map(|f| join(&sorted(plain(f)))));
    let same: Vec<String> = forms.into_iter().map(|f| join(&sorted(f))).collect();
    for (list, cost) in [(replace, costs.accent), (same, 0.0)] {
        if !list.is_empty() {
            out.push(Rule { map: list.join("|"), replace: Some(cost), ..Default::default() });
        }
    }
}

fn alphabet(set: &str, cost: f64, penalty: Option<f64>, locale: Option<&Lang>, costs: &EditCosts, out: &mut Vec<Rule>) {
    let all = expand(set).iter().flat_map(|c| sorted(case_forms(c, locale))).flat_map(|c| accent_forms(&c)).collect::<Vec<_>>();
    let map = join(&sorted(unique(all)));
    out.push(Rule { map: map.clone(), replace: Some(cost), ins_del: Some(cost), swap: Some(cost), penalty });
    out.push(caps(set, locale, costs));
    accented(&map, locale, costs, out);
}

fn first_letters(set: &str, cost: f64, costs: &EditCosts) -> Rule {
    let map: String = sorted(expand(set).iter().map(|c| format!("(^{c})")).collect()).concat() + "(^)";
    Rule { map, replace: Some(cost - costs.first_letter), penalty: Some(costs.first_letter * 2.0), ..Default::default() }
}

/// `alphabet` and `accents` are a string or a list of sets.
fn sets<'a>(v: &'a Value, default: &'a str, cost: f64) -> Vec<(&'a str, f64, Option<f64>)> {
    match v {
        Value::Array(list) => list.iter().filter_map(|s| Some((s["characters"].as_str()?, s["cost"].as_f64()?, s["penalty"].as_f64()))).collect(),
        Value::String(s) if s.is_empty() => vec![],
        v => vec![(v.as_str().unwrap_or(default), cost, None)],
    }
}

/// Rules of a Hunspell `.aff` file.
fn hunspell(v: &Value, locale: Option<&Lang>, out: &mut Vec<Rule>) {
    let costs = edit_costs(&v["costs"]);
    for line in v["aff"].as_str().unwrap_or("").lines() {
        let parts: Vec<&str> = line.split('#').next().unwrap_or("").split_whitespace().collect();
        let both = |map: String, cost: f64| Rule { map, replace: Some(cost), swap: Some(cost), ..Default::default() };
        let cased = |map: &str| {
            let list = unique(letters(map).iter().filter(|a| *a != "|").map(|s| case_forms(s, locale)).filter(|f| f.len() > 1).map(|f| join(&f)));
            Rule { map: list.join("|"), replace: Some(costs.caps), ..Default::default() }
        };
        match parts[..] {
            ["MAP", n] | ["KEY", n] | ["TRY", n] if n.bytes().all(|b| b.is_ascii_digit()) => {}
            ["MAP", map] => {
                out.push(both(map.to_owned(), costs.map));
                accented(map, locale, &costs, out);
                out.push(cased(map));
            }
            ["KEY", map] => {
                let keys = letters(map);
                let pairs: Vec<String> = keys.windows(2).filter(|p| p[0] != "|" && p[1] != "|").map(join).collect();
                let upper: Vec<String> = pairs.iter().map(|p| uni::upper_in(p, locale)).collect();
                out.push(both(unique(pairs.into_iter().chain(upper)).join("|"), costs.keyboard));
                out.push(cased(map));
            }
            ["TRY", set] => {
                alphabet(set, costs.letter, None, locale, &costs, out);
                accented(set, locale, &costs, out);
                out.push(first_letters(set, costs.letter, &costs));
            }
            ["NO-TRY", map] => {
                out.push(Rule { map: map.to_owned(), ins_del: Some((costs.other - costs.letter).max(0.0)), penalty: Some(costs.other + costs.letter), ..Default::default() })
            }
            [kind @ ("REP" | "ICONV" | "OCONV"), from, to] => {
                let to = if to == "0" { "" } else { to };
                let start = if from.starts_with('^') && !to.starts_with('^') { "^" } else { "" };
                let end = if from.ends_with('$') && !to.ends_with('$') { "$" } else { "" };
                let cost = if kind == "REP" { costs.replace } else { costs.convert };
                out.push(Rule { map: join(&[from.to_owned(), format!("{start}{to}{end}")]), replace: Some(cost), ..Default::default() });
            }
            _ => {}
        }
    }
}

fn set_cost(costs: &mut Costs, text: &[char], cost: f64, penalty: f64) {
    let e = costs.entry(text.to_vec()).or_insert((cost, penalty));
    *e = (e.0.min(cost), e.1.max(penalty));
}

impl Weights {
    /// From the `dictionaryInformation` of a dictionary.
    pub fn new(info: &Value) -> Weights {
        let locale = info["locale"].as_str().and_then(case_locale);
        let locale = locale.as_ref();
        let costs = edit_costs(&info["costs"]);
        let mut rules: Vec<Rule> = vec![];
        for r in info["suggestionEditCosts"].as_array().into_iter().flatten() {
            let get = |k: &str| r[k].as_f64();
            rules.push(Rule { map: r["map"].as_str().unwrap_or("").to_owned(), replace: get("replace"), ins_del: get("insDel"), swap: get("swap"), penalty: get("penalty") });
        }
        let own = sets(&info["alphabet"], "a-zA-Z", costs.base);
        own.iter().for_each(|(set, cost, penalty)| alphabet(set, *cost, *penalty, locale, &costs, &mut rules));
        rules.extend(own.iter().map(|(set, cost, _)| first_letters(set, *cost, &costs)));
        for (set, cost, penalty) in sets(&info["accents"], "\u{300}-\u{341}", costs.accent) {
            let marks: Vec<String> = expand(set).iter().map(|c| nfd(c).chars().filter(|c| uni::is(*c, uni::M)).collect()).collect();
            rules.push(Rule { map: join(&marks), replace: Some(cost), ins_del: Some(cost), penalty, ..Default::default() });
        }
        hunspell(&info["hunspellInformation"], locale, &mut rules);
        rules.push(Rule { map: "1234567890-.".into(), ins_del: Some(1.0), penalty: Some(200.0), ..Default::default() });
        let mut w = Weights::default();
        rules.iter().for_each(|r| w.add(r));
        for a in info["adjustments"].as_array().into_iter().flatten() {
            if let (Some(re), Some(n)) = (a["regexp"].as_str().and_then(|r| JsRegex::new(r, "")), a["penalty"].as_f64()) {
                w.adjustments.push((re, n));
            }
        }
        w
    }

    fn add(&mut self, rule: &Rule) {
        let map: String = rule.map.chars().map(|c| if "+∙•・●".contains(c) { '∙' } else { c }).collect();
        for part in map.split('|') {
            let set: Vec<Vec<char>> = letters(part).iter().flat_map(|s| accent_forms(s)).map(|s| s.chars().collect()).collect();
            self.longest = set.iter().map(Vec::len).fold(self.longest, usize::max);
            let penalty = rule.penalty.unwrap_or(0.0);
            if let Some(cost) = rule.ins_del {
                set.iter().filter(|s| !s.is_empty()).for_each(|s| set_cost(&mut self.ins_del, s, cost, penalty));
            }
            for (pairs, cost) in [(&mut self.replace, rule.replace), (&mut self.swap, rule.swap)] {
                let Some(cost) = cost else { continue };
                for left in &set {
                    let to = pairs.entry(left.clone()).or_default();
                    set.iter().filter(|right| *right != left && !right.is_empty()).for_each(|right| set_cost(to, right, cost, penalty));
                }
            }
        }
    }

    /// `editDistanceWeighted`
    pub fn distance(&self, from: &str, to: &str) -> f64 {
        const COST: f64 = 110.0;
        let letters = |w: &str| std::iter::once('^').chain(w.chars()).chain(['$']).collect::<Vec<char>>();
        let (a, b) = (letters(from), letters(to));
        let mut pool = Pool { heap: Heap::new(|x: &Place, y: &Place| if x.2 == y.2 { y.0 + y.1 <= x.0 + x.1 } else { x.2 < y.2 }), grid: vec![], width: b.len() };
        pool.add((0, 0, 0.0, 0.0, 0));
        let ends = |at: usize, text: &[char]| at + 1..=text.len().min(at + self.longest);
        let mut best = 0.0;
        while let Some((ai, bi, c, p)) = pool.next() {
            if ai == a.len() && bi == b.len() {
                best = c + p;
                break;
            }
            let (x, y) = (a.get(ai), b.get(bi));
            if x == b.get(bi + 1) && a.get(ai + 1) == y {
                pool.add((ai + 2, bi + 2, c + COST, p, 0));
            }
            if y.is_some() {
                pool.add((ai, bi + 1, c + COST, p, 0));
            }
            if x.is_some() {
                pool.add((ai + 1, bi, c + COST, p, 0));
            }
            for e in ends(ai, &a) {
                if let Some(n) = self.ins_del.get(&a[ai..e]) {
                    pool.add((e, bi, c + n.0, p + n.1, 0));
                }
            }
            for e in ends(bi, &b) {
                if let Some(n) = self.ins_del.get(&b[bi..e]) {
                    pool.add((ai, e, c + n.0, p + n.1, 0));
                }
            }
            for mid in ends(ai, &a) {
                let Some(list) = self.swap.get(&a[ai..mid]) else { continue };
                for e in ends(mid, &a) {
                    let (first, second) = (&a[ai..mid], &a[mid..e]);
                    if let Some(n) = list.get(second)
                        && b[bi..].strip_prefix(second).is_some_and(|r| r.starts_with(first))
                    {
                        pool.add((e, bi + e - ai, c + n.0, p + n.1, 0));
                    }
                }
            }
            for mid in ends(ai, &a) {
                let Some(list) = self.replace.get(&a[ai..mid]) else { continue };
                for e in ends(bi, &b) {
                    if let Some(n) = list.get(&b[bi..e]) {
                        pool.add((mid, e, c + n.0, p + n.1, 0));
                    }
                }
            }
            if let (Some(x), Some(y)) = (x, y) {
                pool.add((ai + 1, bi + 1, if x == y { c } else { c + COST }, p, 0));
            }
        }
        let found = |re: &JsRegex| {
            let mut out = vec![];
            re.find_all(to, &mut out);
            !out.is_empty()
        };
        best + self.adjustments.iter().filter(|(re, _)| found(re)).map(|a| a.1).sum::<f64>()
    }
}

/// Letters used of both words, cost, penalty and number.
type Place = (usize, usize, f64, f64, usize);

/// `CandidatePool`
struct Pool {
    heap: Heap<Place>,
    /// Cost and number of the best candidate; the end of a row shares its place with the start of the next, as in cspell.
    grid: Vec<Option<(f64, usize)>>,
    width: usize,
}

impl Pool {
    fn add(&mut self, mut n: Place) {
        let i = n.0 * self.width + n.1;
        if i >= self.grid.len() {
            self.grid.resize(i + 1, None);
        }
        let id = match self.grid[i] {
            Some(g) if g.0 <= n.2 => return,
            Some(g) => g.1 + 1,
            None => 0,
        };
        self.grid[i] = Some((n.2, id));
        n.4 = id;
        self.heap.add(n);
    }

    fn next(&mut self) -> Option<(usize, usize, f64, f64)> {
        while let Some(n) = self.heap.pop() {
            if self.grid[n.0 * self.width + n.1].is_some_and(|g| g.1 == n.4) {
                return Some((n.0, n.1, n.2, n.3));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distances() {
        let info: Value = serde_json::from_str(r#"{"alphabet": "a-z", "suggestionEditCosts": [{"map": "(ie)(ei)", "replace": 50}, {"map": "l(ll)", "replace": 75}]}"#).unwrap();
        let w = Weights::new(&info);
        assert_eq!(w.distance("recieve", "receive"), 50.0);
        assert_eq!(w.distance("helo", "hello"), 75.0);
        assert_eq!(w.distance("foobar", "Foobar"), 1.0);
        assert_eq!(w.distance("cat", "cut"), 100.0);
    }
}
