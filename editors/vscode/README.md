# cspell-rs for VS Code

Checks spelling while you type, with the same rules, configuration files and dictionaries as `cspell` on the command line.

- Unknown words are underlined; the quick fix (`Cmd+.` or `Ctrl+.`) offers close words.
- The quick fix also adds a word to the nearest configuration file, or to a dictionary with `addWords`. Without a configuration it creates `cspell.json` in the workspace folder.
- Changes of configuration files and dictionaries apply right away.
- `files`, `ignorePaths`, `overrides` and `useGitignore` decide which files are checked, as for `cspell` without arguments.

Turn off the extension "Code Spell Checker", otherwise every word is reported twice.

| Setting | Default | |
| --- | --- | --- |
| `cspell-rs.enable` | `true` | Check spelling |
| `cspell-rs.path` | | Program to use instead of the one in the extension |
| `cspell-rs.diagnosticLevel` | `Information` | `Error`, `Warning`, `Information` or `Hint` |
| `cspell-rs.numSuggestions` | `8` | Suggestions for each word |
| `cspell-rs.trace.server` | `off` | Log messages to the output panel |

`cSpell.*` settings of "Code Spell Checker" are not read. `cspell.config.js` and other JavaScript configuration files are read without running them; one that has to be run is refused with a message.
