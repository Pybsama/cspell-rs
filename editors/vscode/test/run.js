// Runs suite.js in a real VS Code with its own settings and extensions folders.
// VSCODE: the program (default: the one behind `code`). VSIX: test an installed package instead of this folder.
const { execFileSync, spawn } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

function editor() {
	if (process.env.VSCODE) return process.env.VSCODE;
	const code = fs.realpathSync(execFileSync('which', ['code'], { encoding: 'utf8' }).trim());
	const app = code.split('/Contents/')[0];
	if (!app.endsWith('.app')) throw new Error('Set VSCODE to the VS Code program');
	const programs = fs.readdirSync(path.join(app, 'Contents/MacOS'));
	return path.join(app, 'Contents/MacOS', programs[0]);
}

// Sockets need a short path.
const dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'csrs-')));
const work = path.join(dir, 'my project');
fs.mkdirSync(path.join(dir, 'user/User'), { recursive: true });
fs.mkdirSync(path.join(work, 'src'), { recursive: true });
const server = process.env.VSIX ? {} : { 'cspell-rs.path': process.env.SERVER ?? path.resolve(__dirname, `../../../target/dev-fast/cspell-rs${process.platform === 'win32' ? '.exe' : ''}`) };
fs.writeFileSync(path.join(dir, 'user/User/settings.json'), JSON.stringify({
	...server, 'security.workspace.trust.enabled': false, 'telemetry.telemetryLevel': 'off', 'update.mode': 'none',
	'extensions.autoUpdate': false, 'workbench.startupEditor': 'none', 'chat.commandCenter.enabled': false,
}));
fs.writeFileSync(path.join(work, 'cspell.json'), '{\n  "version": "0.2",\n  "words": [\n    "alphaz"\n  ]\n}\n');
fs.writeFileSync(path.join(work, 'src/a.ts'), '// 😀 A recieve box\nconst alphaz = "blurgg";\n');

const common = [`--user-data-dir=${dir}/user`, `--extensions-dir=${dir}/ext`];
if (process.env.VSIX) {
	const args = [...common, '--install-extension', path.resolve(process.env.VSIX)];
	// Windows starts scripts only through the shell, which wants quotes.
	if (process.platform === 'win32') execFileSync(`"${path.join(path.dirname(editor()), 'bin/code.cmd')}"`, args.map((a) => `"${a}"`), { stdio: 'inherit', shell: true });
	else execFileSync('code', args, { stdio: 'inherit' });
}
// Without a package this folder is the extension; with one, an empty extension carries the tests.
let development = path.resolve(__dirname, '..');
if (process.env.VSIX) {
	development = path.join(dir, 'empty');
	fs.mkdirSync(development);
	fs.writeFileSync(path.join(development, 'package.json'), '{"name":"empty","publisher":"local","version":"0.0.1","engines":{"vscode":"*"}}');
}
const result = path.join(dir, 'result.txt');
const child = spawn(editor(), [
	work, ...common, `--extensionDevelopmentPath=${development}`, `--extensionTestsPath=${path.join(__dirname, 'suite.js')}`,
	'--skip-welcome', '--skip-release-notes', '--disable-gpu', '--disable-updates', '--no-sandbox',
], { env: { ...process.env, RESULT: result, WORK: work, ELECTRON_RUN_AS_NODE: undefined }, stdio: process.env.VERBOSE ? 'inherit' : 'ignore' });
const timer = setTimeout(() => child.kill(), Number(process.env.LIMIT ?? 60000));
child.on('exit', (code) => {
	clearTimeout(timer);
	console.log(fs.existsSync(result) ? fs.readFileSync(result, 'utf8').trim() : 'The tests did not run');
	if (process.env.KEEP) console.log(dir);
	else fs.rmSync(dir, { recursive: true, force: true });
	process.exit(code === 0 ? 0 : 1);
});
