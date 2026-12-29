// Regenerates assets/ from an installed cspell. Usage: node extract.mjs <node_modules dir> <assets dir>
import fs from 'node:fs';
import path from 'node:path';
import zlib from 'node:zlib';
import { pathToFileURL } from 'node:url';

const nm = fs.realpathSync(process.argv[2]) + '/';
const out = process.argv[3];
const L = await import(pathToFileURL(nm + 'cspell-lib/' + JSON.parse(fs.readFileSync(nm + 'cspell-lib/package.json', 'utf8')).exports['.'].import).href);
const { definitions } = await import(pathToFileURL(nm + '@cspell/filetypes/dist/definitions.js').href);
const version = JSON.parse(fs.readFileSync(nm + 'cspell/package.json', 'utf8')).version;

const drop = new Set(['source', '__imports', '__importRef', '__source', 'sourceURL', '_weightMap', 'plugins', 'reporters', '$schema', 'description', 'readonly', 'dictionaryInformation']);
const settings = await L.getDefaultSettings();
const clean = JSON.parse(JSON.stringify({ ...settings, dictionaryDefinitions: undefined }, (k, v) => (v instanceof RegExp ? v.toString() : drop.has(k) ? undefined : v)));

const words = [], sugs = [], packages = new Set();
clean.dictionaryDefinitions = [];
for (const d of settings.dictionaryDefinitions) {
    const o = { name: d.name };
    for (const k of ['ignoreForbiddenWords', 'noSuggest', 'useCompounds', 'repMap', 'flagWords', 'ignoreWords', 'words', 'dictionaryInformation']) if (d[k] !== undefined) o[k] = d[k];
    if (d.path) {
        const c = await L.getDictionary({ dictionaryDefinitions: [d], dictionaries: [d.name], words: [] });
        const dict = c.dictionaries.find((q) => q.name === d.name);
        o.embedded = true;
        words.push('@@' + d.name);
        for (const w of dict.trie.words()) words.push(w);
        packages.add(path.relative(nm, d.path).split('/').slice(0, 2).join('/'));
    }
    if (d.suggestWords) {
        // These have no file; the package has the name of the list.
        const pkg = '@cspell/dict-' + d.name.replace(/^en-(gb|us)-/, 'en-');
        if (fs.existsSync(nm + pkg)) packages.add(pkg);
        o.embeddedSuggestions = true;
        const def = new Map();
        for (const line of d.suggestWords) {
            const [w, s = ''] = line.split('->');
            const list = def.get(w.trim()) || new Set();
            s.split(',').map((x) => x.trim()).filter(Boolean).forEach((x) => list.add(x));
            def.set(w.trim(), list);
        }
        o.size = def.size + (d.flagWords?.length || 0);
        sugs.push('@@' + d.name, ...[...def].map(([w, s]) => w + '\t' + [...s].join(', ')));
    }
    clean.dictionaryDefinitions.push(o);
}
fs.mkdirSync(out, { recursive: true });
const zst = (name, lines) => fs.writeFileSync(path.join(out, name), zlib.zstdCompressSync(lines.join('\n'), { params: { [zlib.constants.ZSTD_c_compressionLevel]: 19 } }));
zst('words.zst', words);
zst('suggestions.zst', sugs);
fs.writeFileSync(path.join(out, 'default.json'), JSON.stringify(clean).replaceAll(nm, '/__bundled__/'));
fs.writeFileSync(path.join(out, 'filetypes.json'), JSON.stringify(definitions));
const row = (p) => {
    const text = fs.readFileSync(nm + p + '/LICENSE', 'utf8');
    const owners = [...text.matchAll(/^Copyright \(c\) (.*)$/gm)].map((m) => m[1].replace(/ <[^>]*>/g, '')).join('; ');
    return `| ${p} | ${JSON.parse(fs.readFileSync(nm + p + '/package.json', 'utf8')).license} | ${owners || 'Street Side Software'} |`;
};
fs.writeFileSync(path.join(out, 'DICTIONARIES.md'), `Dictionaries bundled from cspell ${version}

They come from <https://github.com/streetsidesoftware/cspell-dicts>. Only the form changed: \`words.zst\` and \`suggestions.zst\` hold the same words and suggestions as compressed lists.

| Package | Licence | Copyright |
| --- | --- | --- |
${[...packages].map(row).join('\n')}

## Common misspellings

\`@cspell/dict-en-common-misspellings\` is licensed under [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/), and so are its entries in \`suggestions.zst\`. Its sources are [Wikipedia: Lists of common misspellings](https://en.wikipedia.org/wiki/Wikipedia:Lists_of_common_misspellings) and the word list of [typos](https://github.com/crate-ci/typos) (MIT).

## English

The words of \`@cspell/dict-en_us\` come from the Hunspell dictionaries at <http://wordlist.aspell.net/hunspell-readme/>, which are made from SCOWL.

## Text of the licences

The MIT licence, with the copyright of each row above:

${fs.readFileSync(nm + '@cspell/dict-en_us/LICENSE', 'utf8').split('\n').slice(4).join('\n').trim()}

\`@cspell/dict-django\`:

${fs.readFileSync(nm + '@cspell/dict-django/LICENSE', 'utf8').trimEnd()}
`);
console.log(version, words.length, sugs.length);
