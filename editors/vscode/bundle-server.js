// Copies the server and the licences into the extension. Usage: node bundle-server.js [program]
const fs = require('node:fs');
const path = require('node:path');
const root = path.join(__dirname, '../..');
const name = process.platform === 'win32' ? 'cspell-rs.exe' : 'cspell-rs';
const from = process.argv[2] ? path.resolve(process.argv[2]) : path.join(root, 'target/release', name);
if (!fs.existsSync(from)) throw new Error('Run "cargo build --release" first');
const bin = path.join(__dirname, 'bin');
fs.rmSync(bin, { recursive: true, force: true });
fs.mkdirSync(bin);
fs.copyFileSync(from, path.join(bin, name));
fs.chmodSync(path.join(bin, name), 0o755);
for (const file of ['LICENSE', 'CHANGELOG.md']) fs.copyFileSync(path.join(root, file), path.join(__dirname, file));

// The licences of the crates, then of the packages in dist/extension.js.
const texts = [fs.readFileSync(path.join(root, 'THIRD-PARTY.txt'), 'utf8')];
const seen = new Set();
const add = (package_) => {
    if (seen.has(package_)) return;
    seen.add(package_);
    const dir = path.join(__dirname, 'node_modules', package_);
    const { version, license, dependencies = {} } = JSON.parse(fs.readFileSync(path.join(dir, 'package.json'), 'utf8'));
    const file = fs.readdirSync(dir).find((f) => /^licen[cs]e/i.test(f));
    const line = '='.repeat(80);
    texts.push(`${line}\n${package_} ${version} (${license})\n${line}\n\n${file ? fs.readFileSync(path.join(dir, file), 'utf8').trim() : ''}\n`);
    Object.keys(dependencies).forEach(add);
};
add('vscode-languageclient');
fs.writeFileSync(path.join(bin, 'THIRD-PARTY.txt'), texts.join('\n'));
fs.copyFileSync(path.join(root, 'assets/DICTIONARIES.md'), path.join(bin, 'DICTIONARIES.md'));
