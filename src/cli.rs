//! Options of the command line.
use crate::term::Paint;
use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{ArgAction, Args, Command, CommandFactory, Parser};
use std::ffi::OsString;
use std::io::IsTerminal;

const AFTER: &str = "Commands:
  lint          Check spelling (default)
  trace         Show which dictionaries contain a word
  check         Show whole files with the unknown words in color
  suggestions   Show similar words
  dictionaries  List dictionaries
  init          Create or change a configuration file
  link          Add settings to the configuration of the user
  lsp           Language server for editors

Use \"cspell-rs <command> --help\" for the options of a command, and \"--help --verbose\" for every option.";

/// Options that most commands have.
#[derive(Args)]
pub struct Common {
    /// Configuration file to use; can be used multiple times
    #[arg(short, long, value_name = "cspell.json")]
    pub config: Vec<String>,
    /// Force color
    #[arg(long, overrides_with = "no_color")]
    pub color: bool,
    /// Turn off color
    #[arg(long, overrides_with = "color")]
    pub no_color: bool,
    /// Load the default configuration and dictionaries
    #[arg(long, overrides_with = "no_default_configuration", hide = true)]
    pub default_configuration: bool,
    /// Do not load the default configuration and dictionaries
    #[arg(long, overrides_with = "default_configuration")]
    pub no_default_configuration: bool,
    /// Run JavaScript configuration files and reporters with Node; only for projects you trust
    #[arg(long)]
    pub allow_js: bool,
    /// Declare an execution flag value
    #[arg(short, long, value_name = "flag:value", hide = true)]
    pub flag: Vec<String>,
}

/// Value of an option that can be turned on and off.
pub fn either(on: bool, off: bool) -> Option<bool> {
    (on || off).then_some(on)
}

impl Common {
    pub fn default_configuration(&self) -> Option<bool> {
        either(self.default_configuration, self.no_default_configuration)
    }

    pub fn paint(&self) -> Paint {
        // As in cspell, an empty value does not count.
        let off = std::env::var("NO_COLOR").is_ok_and(|v| !v.is_empty() && v != "false");
        Paint(!self.no_color && (self.color || !off && std::io::stdout().is_terminal()))
    }
}

#[derive(Parser)]
#[command(name = "cspell-rs", version, about = "Check spelling. Reads cspell configuration files and prints cspell output.", after_help = AFTER)]
pub struct Lint {
    /// Files, folders or glob patterns to check, relative to the root; stdin or stdin://<path> reads standard input, file://<path> takes the path as it is
    pub globs: Vec<String>,
    #[command(flatten)]
    pub common: Common,
    /// Search for a configuration file near each file
    #[arg(long, overrides_with = "no_config_search", hide = true)]
    pub config_search: bool,
    /// Do not search for a configuration file near each file
    #[arg(long, overrides_with = "config_search")]
    pub no_config_search: bool,
    /// Folder where the search for configuration files stops
    #[arg(long, value_name = "dir")]
    pub stop_config_search_at: Vec<String>,
    /// Show more about the files being checked; use it twice for even more
    #[arg(short, long, action = ArgAction::Count)]
    pub verbose: u8,
    /// Set language locales, i.e. "en,fr"
    #[arg(long, alias = "local")]
    pub locale: Option<String>,
    /// Force the file type for unknown extensions
    #[arg(long, alias = "languageId", value_name = "file-type")]
    pub language_id: Option<String>,
    /// Only output the words not found in the dictionaries
    #[arg(long, alias = "wordsOnly")]
    pub words_only: bool,
    /// Only output the first instance of a word
    #[arg(short, long)]
    pub unique: bool,
    /// Exclude files matching the glob pattern; can be used multiple times
    #[arg(short, long, value_name = "glob")]
    pub exclude: Vec<String>,
    /// File with one path per line, or stdin; filtered by the globs
    #[arg(long, value_name = "path or stdin")]
    pub file_list: Vec<String>,
    /// Files to check; filtered by the globs
    #[arg(long, alias = "files", num_args = 0.., value_name = "file")]
    pub file: Option<Vec<String>>,
    /// Check the files of --file and --file-list even if they are excluded
    #[arg(long)]
    pub force_check: bool,
    /// Check files of --file and --file-list behind symbolic links
    #[arg(long, overrides_with = "no_follow_symlinks")]
    pub follow_symlinks: bool,
    /// Skip files behind symbolic links
    #[arg(long, overrides_with = "follow_symlinks", hide = true)]
    pub no_follow_symlinks: bool,
    /// Do not show the spelling errors
    #[arg(long)]
    pub no_issues: bool,
    /// Turn off progress messages
    #[arg(long)]
    pub no_progress: bool,
    /// Turn off the summary message
    #[arg(long)]
    pub no_summary: bool,
    /// Suppress all output
    #[arg(short, long)]
    pub silent: bool,
    /// Do not return an exit code if issues are found
    #[arg(long)]
    pub no_exit_code: bool,
    /// Only show spelling issues or errors
    #[arg(long)]
    pub quiet: bool,
    /// Exit after the first file with an issue or error
    #[arg(long)]
    pub fail_fast: bool,
    /// Process all files even if there is an error
    #[arg(long, overrides_with = "fail_fast", hide = true)]
    pub no_fail_fast: bool,
    /// Continue even if there is a configuration error
    #[arg(long)]
    pub continue_on_error: bool,
    /// Root folder
    #[arg(short, long, value_name = "folder")]
    pub root: Option<String>,
    /// Show paths relative to the root (default)
    #[arg(long, hide = true)]
    pub relative: bool,
    /// Show absolute paths
    #[arg(long)]
    pub no_relative: bool,
    /// Show the text around an issue
    #[arg(long)]
    pub show_context: bool,
    /// Show spelling suggestions
    #[arg(long, overrides_with = "no_show_suggestions")]
    pub show_suggestions: bool,
    /// Do not show fixes
    #[arg(long, overrides_with = "show_suggestions")]
    pub no_show_suggestions: bool,
    /// Error if no files are found (default)
    #[arg(long, hide = true)]
    pub must_find_files: bool,
    /// Do not error if no files are found
    #[arg(long)]
    pub no_must_find_files: bool,
    #[arg(long, hide = true)]
    pub legacy: bool,
    /// Only check files that changed since the last run
    #[arg(long, overrides_with = "no_cache")]
    pub cache: bool,
    /// Do not use the cache, even if the configuration turns it on
    #[arg(long, overrides_with = "cache")]
    pub no_cache: bool,
    /// Forget the results of earlier runs
    #[arg(long)]
    pub cache_reset: bool,
    /// How to detect changed files
    #[arg(long, value_name = "strategy", value_parser = ["content", "metadata"])]
    pub cache_strategy: Option<String>,
    /// File or folder of the cache [default: .cspellcache]
    #[arg(long, value_name = "path")]
    pub cache_location: Option<String>,
    /// Output to use: default or @cspell/cspell-json-reporter; can be used multiple times
    #[arg(long, value_name = "name")]
    pub reporter: Vec<String>,
    /// Include files and folders starting with a period
    #[arg(long)]
    pub dot: bool,
    /// Follow symbolic links when matching globs
    #[arg(long, overrides_with = "no_glob_symlinks")]
    pub glob_symlinks: bool,
    /// Do not follow symbolic links when matching globs
    #[arg(long, overrides_with = "glob_symlinks", hide = true)]
    pub no_glob_symlinks: bool,
    /// Ignore files listed in .gitignore files
    #[arg(long, overrides_with = "no_gitignore")]
    pub gitignore: bool,
    /// Do not use .gitignore files
    #[arg(long, overrides_with = "gitignore")]
    pub no_gitignore: bool,
    /// Do not search for .gitignore files past this folder
    #[arg(long, value_name = "path")]
    pub gitignore_root: Vec<String>,
    /// Report unknown cspell directives in files
    #[arg(long, overrides_with = "no_validate_directives")]
    pub validate_directives: bool,
    /// Do not report unknown cspell directives
    #[arg(long, overrides_with = "validate_directives", hide = true)]
    pub no_validate_directives: bool,
    /// Skip files larger than this, i.e. 1MB, 50KB
    #[arg(long, value_name = "size")]
    pub max_file_size: Option<String>,
    /// Enable a dictionary by name
    #[arg(long, value_name = "name")]
    pub dictionary: Vec<String>,
    /// Disable a dictionary by name
    #[arg(long, value_name = "name")]
    pub disable_dictionary: Vec<String>,
    #[arg(long, value_name = "name", hide = true)]
    pub no_dictionary: Vec<String>,
    /// Which unknown words to report
    #[arg(long, value_name = "level", value_parser = ["all", "simple", "typos", "flagged"])]
    pub report: Option<String>,
    /// Text to show for each problem; see --help --issue-template
    #[arg(long, value_name = "template", num_args = 0..=1, default_missing_value = "")]
    pub issue_template: Option<String>,
    /// Collect the files, but do not check them
    #[arg(long, hide = true)]
    pub skip_validation: bool,
    /// Accepted as in cspell, without an effect
    #[arg(long, hide = true)]
    pub issues_summary_report: bool,
    /// Show where the time went
    #[arg(long, hide = true)]
    pub show_perf_summary: bool,
    /// Show the settings of each file
    #[arg(long, hide = true)]
    pub debug: bool,
}

/// Show which dictionaries contain a word.
#[derive(Parser)]
#[command(name = "cspell-rs trace")]
pub struct Trace {
    pub words: Vec<String>,
    #[command(flatten)]
    pub common: Common,
    /// Set language locales, i.e. "en,fr"
    #[arg(long)]
    pub locale: Option<String>,
    /// File type to use, i.e. "php" or "scala"
    #[arg(long, alias = "languageId", value_name = "language")]
    pub language_id: Option<String>,
    /// Turn on allowCompoundWords
    #[arg(long, alias = "allowCompoundWords", overrides_with = "no_allow_compound_words")]
    pub allow_compound_words: bool,
    /// Turn off allowCompoundWords
    #[arg(long, overrides_with = "allow_compound_words")]
    pub no_allow_compound_words: bool,
    /// Ignore case and accents when searching for words (default)
    #[arg(long, overrides_with = "no_ignore_case")]
    pub ignore_case: bool,
    /// Do not ignore case and accents when searching for words
    #[arg(long, overrides_with = "ignore_case")]
    pub no_ignore_case: bool,
    /// Enable a dictionary by name; can be used multiple times
    #[arg(long, value_name = "name")]
    pub dictionary: Vec<String>,
    /// Disable a dictionary by name; can be used multiple times
    #[arg(long, value_name = "name")]
    pub no_dictionary: Vec<String>,
    /// How to show where a dictionary is
    #[arg(long, value_name = "format", default_value = "long", value_parser = ["hide", "short", "long", "full"])]
    pub dictionary_path: String,
    /// Read words from standard input
    #[arg(long)]
    pub stdin: bool,
    /// Show all dictionaries
    #[arg(long)]
    pub all: bool,
    /// Show only dictionaries that have the words
    #[arg(long, conflicts_with = "all")]
    pub only_found: bool,
}

/// Show whole files with the unknown words in color.
#[derive(Parser)]
#[command(name = "cspell-rs check")]
pub struct Check {
    #[arg(required = true)]
    pub files: Vec<String>,
    #[command(flatten)]
    pub common: Common,
    /// Report unknown cspell directives in files
    #[arg(long, overrides_with = "no_validate_directives")]
    pub validate_directives: bool,
    /// Do not report unknown cspell directives
    #[arg(long, overrides_with = "validate_directives")]
    pub no_validate_directives: bool,
    /// Output the results as JSON
    #[arg(long)]
    pub json: bool,
    /// Do not return an exit code if issues are found
    #[arg(long)]
    pub no_exit_code: bool,
}

/// Show similar words.
#[derive(Parser)]
#[command(name = "cspell-rs suggestions")]
pub struct Suggest {
    pub words: Vec<String>,
    #[command(flatten)]
    pub common: Common,
    /// Set language locales, i.e. "en,fr"
    #[arg(long)]
    pub locale: Option<String>,
    /// File type to use, i.e. "php" or "scala"
    #[arg(long, alias = "languageId", value_name = "language")]
    pub language_id: Option<String>,
    /// Ignore case and accents when searching for words
    #[arg(short = 's', long, alias = "ignore-case")]
    pub no_strict: bool,
    /// Number of changes allowed to a word
    #[arg(long, value_name = "number", default_value_t = 4.0)]
    pub num_changes: f64,
    /// Number of suggestions
    #[arg(long, value_name = "number", default_value_t = 8)]
    pub num_suggestions: usize,
    /// Do not show more suggestions when several are equally close
    #[arg(long)]
    pub no_include_ties: bool,
    /// Read words from standard input
    #[arg(long)]
    pub stdin: bool,
    /// Ask for words, one at a time
    #[arg(long)]
    pub repl: bool,
    /// Show the cost and the dictionaries of each word
    #[arg(short, long, action = ArgAction::Count)]
    pub verbose: u8,
    /// Use only this dictionary; can be used multiple times
    #[arg(short, long, value_name = "dictionary name")]
    pub dictionary: Vec<String>,
    /// Use only these dictionaries
    #[arg(long, num_args = 1.., value_name = "dictionary names")]
    pub dictionaries: Vec<String>,
}

/// List dictionaries.
#[derive(Parser)]
#[command(name = "cspell-rs dictionaries")]
pub struct Dictionaries {
    #[command(flatten)]
    pub common: Common,
    /// How to show where a dictionary is
    #[arg(long, value_name = "format", default_value = "long", value_parser = ["hide", "short", "long", "full"])]
    pub path_format: String,
    /// Show only enabled dictionaries
    #[arg(long, overrides_with = "no_enabled")]
    pub enabled: bool,
    /// Do not show enabled dictionaries
    #[arg(long, overrides_with = "enabled")]
    pub no_enabled: bool,
    /// Set language locales, i.e. "en,fr"
    #[arg(long)]
    pub locale: Option<String>,
    /// File type to use, i.e. "html", "golang" or "javascript"
    #[arg(long, value_name = "fileType")]
    pub file_type: Option<String>,
    /// Do not show the location of the dictionary
    #[arg(long)]
    pub no_show_location: bool,
    /// Show the file types of the dictionary
    #[arg(long)]
    pub show_file_types: bool,
    /// Show the locales of the dictionary
    #[arg(long)]
    pub show_locales: bool,
}

/// Create or change a configuration file.
#[derive(Parser)]
#[command(name = "cspell-rs init")]
pub struct Init {
    /// Configuration file to change; the one in the current folder if not given
    #[arg(short, long, value_name = "path", conflicts_with_all = ["output", "format"])]
    pub config: Option<String>,
    /// Write to this new file
    #[arg(short, long, value_name = "path")]
    pub output: Option<String>,
    /// Format of a new file [default: yaml]
    #[arg(long, value_name = "format", value_parser = ["yaml", "yml", "json", "jsonc"])]
    pub format: Option<String>,
    /// Import a configuration file or dictionary package
    #[arg(long, value_name = "path|package")]
    pub import: Vec<String>,
    /// Locale to use when checking, i.e. en, en-US, de
    #[arg(long)]
    pub locale: Option<String>,
    /// Enable a dictionary; can be used multiple times
    #[arg(long, value_name = "dictionary")]
    pub dictionary: Vec<String>,
    #[arg(long, hide = true, overrides_with = "no_comments")]
    pub comments: bool,
    /// Do not add comments to the file
    #[arg(long, overrides_with = "comments")]
    pub no_comments: bool,
    /// Remove all comments from the file
    #[arg(long, conflicts_with_all = ["comments", "no_comments"])]
    pub remove_comments: bool,
    /// Add or update the schema reference
    #[arg(long, overrides_with = "no_schema")]
    pub schema: bool,
    /// Do not add the schema reference
    #[arg(long, overrides_with = "schema")]
    pub no_schema: bool,
    /// Write to standard output instead of a file
    #[arg(long)]
    pub stdout: bool,
}

/// Link dictionaries and other settings to the settings of the user
#[derive(Parser)]
#[command(name = "cspell-rs link")]
pub struct Link {
    #[command(subcommand)]
    pub action: Option<LinkAction>,
}

#[derive(clap::Subcommand)]
pub enum LinkAction {
    /// List the linked configuration files
    #[command(alias = "ls")]
    List,
    /// Add configuration files, i.e. of a dictionary package
    #[command(alias = "a")]
    Add {
        #[arg(required = true, value_name = "dictionaries")]
        files: Vec<String>,
    },
    /// Remove linked files by path, package name or id
    #[command(alias = "r")]
    Remove {
        #[arg(required = true, value_name = "paths")]
        names: Vec<String>,
    },
}

/// Name and value of an option as cspell shows them.
fn describe(command: &Command, name: &str) -> String {
    let long = name.trim_start_matches('-').split([' ', '=']).next().unwrap_or_default();
    let Some(arg) = command.get_arguments().find(|a| a.get_long() == Some(long) || name.starts_with('-') && !name.starts_with("--") && a.get_short() == long.chars().next()) else {
        return name.to_owned();
    };
    let short = arg.get_short().map_or(String::new(), |c| format!("-{c}, "));
    let value = arg.get_value_names().filter(|_| arg.get_action().takes_values()).map_or(String::new(), |v| format!(" <{}>", v[0]));
    format!("{short}--{}{value}", arg.get_long().unwrap_or(long))
}

/// Text of an error in the words of cspell.
fn explain(command: &Command, e: &clap::Error) -> Option<String> {
    let text = |kind| match e.get(kind) {
        Some(ContextValue::String(s)) => Some(s.clone()),
        Some(ContextValue::Strings(s)) => Some(s.join(", ")),
        _ => None,
    };
    let arg = text(ContextKind::InvalidArg)?;
    Some(match e.kind() {
        ErrorKind::UnknownArgument => {
            let near = text(ContextKind::SuggestedArg).map_or(String::new(), |s| format!("\n(Did you mean {}?)", s.split(' ').next().unwrap_or_default()));
            format!("error: unknown option '{arg}'{near}")
        }
        ErrorKind::InvalidValue if text(ContextKind::InvalidValue).is_none_or(|v| v.is_empty()) => format!("error: option '{}' argument missing", describe(command, &arg)),
        ErrorKind::InvalidValue => format!(
            "error: option '{}' argument '{}' is invalid. Allowed choices are {}.",
            describe(command, &arg),
            text(ContextKind::InvalidValue)?,
            text(ContextKind::ValidValue)?
        ),
        ErrorKind::ArgumentConflict => format!("error: option '{}' cannot be used with option '{}'", describe(command, &arg), describe(command, &text(ContextKind::PriorArg)?)),
        ErrorKind::MissingRequiredArgument => format!("error: missing required argument '{}'", arg.trim_matches(['<', '>', '.'])),
        _ => return None,
    })
}

/// Reads the options of a command that is named by the first argument.
pub fn command<T: Parser + CommandFactory>(mut args: Vec<OsString>) -> T {
    let name = args.remove(1);
    args[0] = format!("cspell-rs {}", name.to_string_lossy()).into();
    parse(args)
}

/// Reads the options of a command. Prints help or a mistake, then ends the program.
pub fn parse<T: Parser + CommandFactory>(args: Vec<OsString>) -> T {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let given = |names: &[&str]| args[1..end].iter().any(|a| names.iter().any(|n| a == n));
    if given(&["-h", "--help"]) {
        let command = T::command();
        if given(&["--issue-template"]) && command.get_name() == "cspell-rs" {
            println!("{}", crate::template::HELP);
        }
        let mut command = if given(&["-v", "-vv", "--verbose"]) { command.mut_args(|a| a.hide(false)) } else { command };
        let _ = command.print_help();
        std::process::exit(0);
    }
    T::try_parse_from(args).unwrap_or_else(|e| {
        if !e.use_stderr() {
            e.exit();
        }
        match explain(&T::command(), &e) {
            Some(text) => eprintln!("{text}"),
            None => drop(e.print()),
        }
        std::process::exit(1)
    })
}
