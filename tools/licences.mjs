// Writes the licences of all crates in the program. Usage: node licences.mjs > THIRD-PARTY.txt
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';

const meta = JSON.parse(execFileSync('cargo', ['metadata', '--format-version', '1', '--locked'], { maxBuffer: 1 << 28 }));
const nodes = new Map(meta.resolve.nodes.map((n) => [n.id, n]));
const used = new Set();
const visit = (id) => {
    if (used.has(id)) return;
    used.add(id);
    // Crates for building and testing are not part of the program.
    nodes.get(id).deps.filter((d) => d.dep_kinds.some((k) => k.kind === null)).forEach((d) => visit(d.pkg));
};
visit(meta.resolve.root);
used.delete(meta.resolve.root);

const texts = new Map();
const missing = [];
for (const p of meta.packages.filter((p) => used.has(p.id)).sort((a, b) => (a.name < b.name ? -1 : 1))) {
    const dir = path.dirname(p.manifest_path);
    const files = fs.readdirSync(dir).filter((f) => /^(licen[cs]e|copying|notice|copyright|unlicense)/i.test(f) && fs.statSync(path.join(dir, f)).isFile());
    // Any one of the offered licences is enough.
    const mit = files.filter((f) => /mit/i.test(f));
    const chosen = mit.length && / OR |\//.test(p.license) && !/ AND /.test(p.license) ? mit : files;
    if (!chosen.length) missing.push(`${p.name} ${p.version} (${p.license}) ${p.repository ?? ''}`);
    for (const f of chosen) {
        const text = fs.readFileSync(path.join(dir, f), 'utf8').replace(/\r\n/g, '\n').trim();
        texts.set(text, (texts.get(text) ?? new Set()).add(`${p.name} ${p.version} (${p.license})`));
    }
}
const line = '='.repeat(80);
console.log('Crates that are part of cspell-rs, and their licences\n');
if (missing.length) console.log(`These crates name their licence but have no text of it:\n${missing.join('\n')}\n`);
for (const [text, names] of texts) console.log(`${line}\n${[...names].join('\n')}\n${line}\n\n${text}\n`);
