#!/usr/bin/env node
// Starts the program from the package of this system.
'use strict';
const { spawnSync } = require('node:child_process');
const { platform, arch } = process;
const name = `cspell-rs-${platform}-${arch}`;
let program;
try {
    program = require.resolve(`${name}/cspell-rs${platform === 'win32' ? '.exe' : ''}`);
} catch {
    console.error(`cspell-rs: the package ${name} is missing. Install without "--omit=optional", or build the program: https://github.com/tranhuuhuy297/cspell-rs`);
    process.exit(1);
}
const { error, signal, status } = spawnSync(program, process.argv.slice(2), { stdio: 'inherit' });
if (error) {
    console.error(`cspell-rs: ${error.message}`);
    process.exit(1);
}
if (signal) process.kill(process.pid, signal);
process.exitCode = status ?? 1;
