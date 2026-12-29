const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');
const vscode = require('vscode');

const work = process.env.WORK;
const file = (name) => vscode.Uri.file(path.join(work, name));
const lines = [];

function words(uri) {
	return vscode.languages.getDiagnostics(uri).filter((d) => d.source === 'cspell-rs').map((d) => `${d.range.start.line}:${d.range.start.character} ${/\((.*?)\)/.exec(d.message)[1]}`);
}

/** Waits until the unknown words of a text are `wanted`. */
async function expectWords(uri, wanted, limit = 8000) {
	const start = Date.now();
	while (Date.now() - start < limit) {
		if (JSON.stringify(words(uri)) === JSON.stringify(wanted)) return Date.now() - start;
		await new Promise((r) => setTimeout(r, 5));
	}
	assert.deepStrictEqual(words(uri), wanted);
}

async function actions(uri, line, character) {
	const at = new vscode.Position(line, character);
	let list;
	// VS Code cancels the call while other extensions are starting.
	for (let i = 0; !list; i++) {
		list = await vscode.commands.executeCommand('vscode.executeCodeActionProvider', uri, new vscode.Range(at, at)).then((l) => l, (e) => {
			if (i > 20 || !/cancel/i.test(e.message)) throw e;
			return new Promise((r) => setTimeout(r, 200));
		});
	}
	// Without the actions of TypeScript.
	return list.filter((a) => /^(Change to|Add|Ignore) "/.test(a.title));
}

async function run(action) {
	if (action.edit) await vscode.workspace.applyEdit(action.edit);
	if (action.command) await vscode.commands.executeCommand(action.command.command, ...(action.command.arguments ?? []));
}

async function test(name, body) {
	// Each test starts with what the one before left.
	if (lines.some((l) => l.startsWith('FAIL'))) return;
	const start = Date.now();
	try {
		const late = new Promise((_, no) => setTimeout(no, 15000, new Error('Too slow')));
		const note = await Promise.race([body(), late]);
		lines.push(`ok    ${name}${note ? ` (${note})` : ''} ${Date.now() - start} ms`);
	} catch (e) {
		lines.push(`FAIL  ${name}\n${e.stack}`);
	}
	fs.writeFileSync(process.env.RESULT, `VS Code ${vscode.version}\n${lines.join('\n')}`);
}

exports.run = async function () {
	const uri = file('src/a.ts');
	let editor;
	await test('unknown words are shown', async () => {
		editor = await vscode.window.showTextDocument(uri);
		await expectWords(uri, ['0:8 recieve', '1:16 blurgg']);
		const [d] = vscode.languages.getDiagnostics(uri).filter((d) => d.source === 'cspell-rs');
		assert.strictEqual(d.severity, vscode.DiagnosticSeverity.Information);
	});
	await test('a fix replaces the word', async () => {
		const list = await actions(uri, 0, 9);
		assert.strictEqual(list[0].title, 'Change to "receive"');
		assert.strictEqual(list[0].isPreferred, true);
		assert.ok(list.length > 5, list.map((a) => a.title).join());
		await run(list[0]);
		assert.strictEqual(editor.document.lineAt(0).text, '// 😀 A receive box');
		await expectWords(uri, ['1:16 blurgg']);
	});
	await test('a word is added to cspell.json', async () => {
		const add = (await actions(uri, 1, 17)).find((a) => a.title === 'Add "blurgg" to cspell.json');
		await run(add);
		await expectWords(uri, []);
		assert.deepStrictEqual(JSON.parse(fs.readFileSync(path.join(work, 'cspell.json'))).words, ['alphaz', 'blurgg']);
	});
	await test('typing is checked again', async () => {
		await editor.edit((e) => e.insert(new vscode.Position(1, 0), '// xyzzyq\n'));
		return `${await expectWords(uri, ['1:3 xyzzyq'])} ms after the edit`;
	});
	await test('deleting is followed', async () => {
		await editor.edit((e) => e.delete(new vscode.Range(1, 0, 2, 0)));
		await expectWords(uri, []);
	});
	await test('a change of cspell.json on disk is noticed', async () => {
		fs.writeFileSync(path.join(work, 'cspell.json'), '{ "version": "0.2" }');
		await expectWords(uri, ['1:6 alphaz', '1:16 blurgg']);
	});
	await test('a new configuration in a folder is noticed', async () => {
		fs.writeFileSync(path.join(work, 'src/cspell.config.yaml'), 'words:\n  - alphaz\n');
		await expectWords(uri, ['1:16 blurgg']);
	});
	await test('a text without a file is checked', async () => {
		const document = await vscode.workspace.openTextDocument({ language: 'markdown', content: 'some blurgg' });
		await vscode.window.showTextDocument(document);
		await expectWords(document.uri, ['0:5 blurgg']);
	});
	await test('settings apply without a restart', async () => {
		const config = vscode.workspace.getConfiguration('cspell-rs');
		await config.update('diagnosticLevel', 'Warning', vscode.ConfigurationTarget.Global);
		const start = Date.now();
		while (vscode.languages.getDiagnostics(uri)[0]?.severity !== vscode.DiagnosticSeverity.Warning) {
			assert.ok(Date.now() - start < 10000, 'severity did not change');
			await new Promise((r) => setTimeout(r, 20));
		}
		await config.update('enable', false, vscode.ConfigurationTarget.Global);
		await expectWords(uri, []);
		await config.update('enable', true, vscode.ConfigurationTarget.Global);
		await expectWords(uri, ['1:16 blurgg']);
	});
	await test('a wrong path is reported and can be corrected', async () => {
		const config = vscode.workspace.getConfiguration('cspell-rs');
		const before = config.inspect('path').globalValue;
		await config.update('path', '/nowhere/cspell-rs', vscode.ConfigurationTarget.Global);
		await expectWords(uri, []);
		await config.update('path', before, vscode.ConfigurationTarget.Global);
		await expectWords(uri, ['1:16 blurgg']);
	});
	await test('restart works', async () => {
		await vscode.commands.executeCommand('cspell-rs.restart');
		await expectWords(uri, ['1:16 blurgg']);
	});
	if (lines.some((l) => l.startsWith('FAIL'))) throw new Error('Tests failed');
};
