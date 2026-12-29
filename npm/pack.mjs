// Makes the npm packages. Usage: node npm/pack.mjs <out> [<platform>-<arch> <program>]; without a program, the package that users install.
import { spawnSync } from 'node:child_process';
import { chmodSync, cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';

const root = path.join(import.meta.dirname, '..');
const [out, system, program] = process.argv.slice(2);
const systems = ['darwin-arm64', 'darwin-x64', 'linux-arm64', 'linux-x64', 'win32-arm64', 'win32-x64'];
if (!out || (system && (!systems.includes(system) || !program))) throw new Error('Usage: node npm/pack.mjs <out> [<platform>-<arch> <program>]');
const version = /^version = "(.*)"$/m.exec(readFileSync(path.join(root, 'Cargo.toml'), 'utf8'))[1];
const dir = mkdtempSync(path.join(tmpdir(), 'cspell-rs-npm-'));
const copy = (from, to = path.basename(from)) => cpSync(path.join(root, from), path.join(dir, to), { recursive: true });
const common = {
    version,
    license: 'MIT',
    homepage: 'https://github.com/tranhuuhuy297/cspell-rs#readme',
    bugs: 'https://github.com/tranhuuhuy297/cspell-rs/issues',
    repository: { type: 'git', url: 'git+https://github.com/tranhuuhuy297/cspell-rs.git' },
};
let manifest;
if (system) {
    const [os, cpu] = system.split('-');
    const file = os === 'win32' ? 'cspell-rs.exe' : 'cspell-rs';
    cpSync(program, path.join(dir, file));
    chmodSync(path.join(dir, file), 0o755);
    ['LICENSE', 'THIRD-PARTY.txt', 'assets/DICTIONARIES.md'].forEach((f) => copy(f));
    writeFileSync(path.join(dir, 'README.md'), `The program of [cspell-rs](https://www.npmjs.com/package/cspell-rs) for ${system}. Install \`cspell-rs\` instead.\n`);
    manifest = { name: `cspell-rs-${system}`, description: `cspell-rs for ${system}`, ...common, os: [os], cpu: [cpu], preferUnplugged: true };
} else {
    ['README.md', 'LICENSE', 'CHANGELOG.md'].forEach((f) => copy(f));
    copy('npm/bin');
    manifest = {
        name: 'cspell-rs',
        description: 'Spell checker for code: reads cspell.json, prints the same output as cspell, written in Rust',
        keywords: ['cspell', 'spell', 'spelling', 'spellcheck', 'spell checker', 'typo', 'lint', 'linter', 'cli', 'rust'],
        ...common,
        bin: { 'cspell-rs': 'bin/cspell-rs.js' },
        engines: { node: '>=18' },
        optionalDependencies: Object.fromEntries(systems.map((s) => [`cspell-rs-${s}`, version])),
    };
}
writeFileSync(path.join(dir, 'package.json'), `${JSON.stringify(manifest, null, 2)}\n`);
mkdirSync(out, { recursive: true });
const { status } = spawnSync('npm', ['pack', '--silent', '--pack-destination', JSON.stringify(path.resolve(out))], { cwd: dir, stdio: 'inherit', shell: true });
rmSync(dir, { recursive: true });
process.exit(status ?? 1);
