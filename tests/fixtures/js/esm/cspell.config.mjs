import { defineConfig } from 'cspell';
import { readFileSync } from 'node:fs';
import path from 'node:path';
import shared, { extra } from './shared.js';
const words = readFileSync(path.join(import.meta.dirname, 'w.txt'), 'utf8').split('\n').map(s => s.trim()).filter(Boolean);
export default defineConfig({ ...shared, words: [...words, ...extra], patterns: [{ name: 'xy', pattern: /xx\/yy/ }], ignoreRegExpList: ['xy', /block.*?wrld/gs, /helo/], overrides: [{ filename: '*.md', enabled: false }] });
