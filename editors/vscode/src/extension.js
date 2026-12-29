const os = require('node:os');
const path = require('node:path');
const vscode = require('vscode');
const { LanguageClient } = require('vscode-languageclient/node');

const SECTION = 'cspell-rs';
let client;
let output;
/** Starts and stops run one after the other. */
let queue = Promise.resolve();

function settings() {
	return vscode.workspace.getConfiguration(SECTION);
}

function program(context) {
	const own = settings().get('path', '').trim();
	if (own) return own.replace(/^~(?=[/\\])/, os.homedir());
	const name = process.platform === 'win32' ? 'cspell-rs.exe' : 'cspell-rs';
	// Never a bare name: Windows would also look for it in the open project.
	return path.join(context.extensionPath, 'bin', name);
}

async function restart(context) {
	const old = client;
	client = undefined;
	// A server that failed to start cannot be stopped.
	await old?.dispose().catch(() => {});
	if (!settings().get('enable', true)) return;
	const command = program(context);
	const next = new LanguageClient(SECTION, 'cspell-rs', { command, args: ['lsp'] }, {
		documentSelector: [{ scheme: 'file' }, { scheme: 'untitled' }],
		initializationOptions: { diagnosticLevel: settings().get('diagnosticLevel'), numSuggestions: settings().get('numSuggestions') },
		synchronize: { configurationSection: SECTION },
		outputChannel: output,
	});
	try {
		await next.start();
		client = next;
	} catch (error) {
		next.dispose().catch(() => {});
		const open = 'Open Settings';
		vscode.window.showErrorMessage(`cspell-rs: could not start "${command}": ${error.message ?? error}`, open).then((choice) => {
			if (choice === open) vscode.commands.executeCommand('workbench.action.openSettings', `${SECTION}.path`);
		});
	}
}

exports.activate = function (context) {
	output = vscode.window.createOutputChannel('cspell-rs', { log: true });
	const start = () => (queue = queue.then(() => restart(context)));
	context.subscriptions.push(
		output,
		vscode.commands.registerCommand('cspell-rs.restart', start),
		vscode.commands.registerCommand('cspell-rs.showOutput', () => output.show()),
		vscode.workspace.onDidChangeConfiguration((e) => {
			if (e.affectsConfiguration('cspell-rs.path') || e.affectsConfiguration('cspell-rs.enable')) start();
		}),
	);
	return start();
};

exports.deactivate = function () {
	return queue.then(() => client?.dispose()).catch(() => {});
};
