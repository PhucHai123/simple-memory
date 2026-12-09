//! The `sm` CLI definition built with clap's builder API, preserving every subcommand, flag name,
//! positional, default and help string.

use std::str::FromStr;

use clap::builder::PossibleValuesParser;
use clap::error::ErrorKind;
use clap::{Arg, ArgAction, ArgMatches, Command};

use crate::cli::CliOut;
use crate::service::setup::HOOK_TARGETS;

/// Process exit requested during CLI parsing (`0` for `--help`/`--version`, `2` for parse errors).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exit(pub i32);

/// Parsed CLI integer: canonical decimal string plus saturating `i64` (values past `i64::MAX`
/// saturate cleanly instead of overflowing pagination or usage logs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliInt {
    pub text: String,
    pub value: i64,
}

impl CliInt {
    #[cfg(test)]
    pub fn from_i64(n: i64) -> CliInt {
        CliInt {
            text: n.to_string(),
            value: n,
        }
    }
}

impl FromStr for CliInt {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let s = raw.trim();
        let (neg, digits) = if let Some(rest) = s.strip_prefix('-') {
            (true, rest)
        } else if let Some(rest) = s.strip_prefix('+') {
            (false, rest)
        } else {
            (false, s)
        };
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("invalid integer value: '{raw}'"));
        }
        let trimmed = digits.trim_start_matches('0');
        let text = if trimmed.is_empty() {
            "0".to_string()
        } else if neg {
            format!("-{trimmed}")
        } else {
            trimmed.to_string()
        };
        let value = text
            .parse::<i64>()
            .unwrap_or(if neg { i64::MIN } else { i64::MAX });
        Ok(CliInt { text, value })
    }
}

fn parse_bias_arg(raw: &str) -> Result<String, String> {
    crate::service::query::parse_bias(raw)
        .map(|_| raw.to_string())
        .map_err(|e| e.msg)
}

fn parse_float_arg(raw: &str) -> Result<f64, String> {
    raw.trim()
        .parse::<f64>()
        .map_err(|_| format!("invalid float value: '{raw}'"))
}

const SINCE_HELP: &str = "Keep items with as_of on or after this time: an ISO 8601 date or timestamp, \
                          or a relative form such as 30m, 24h, 7d or 2w (minutes, hours, days or weeks back)";
const UNTIL_HELP: &str = "Keep items with as_of on or before this time: an ISO 8601 date or timestamp \
                          (a date includes the full day), or a relative form such as 30m, 24h, 7d or 2w";

fn flag(id: &'static str, long: &'static str, help: &'static str) -> Arg {
    Arg::new(id)
        .long(long)
        .action(ArgAction::SetTrue)
        .help(help)
}

fn opt_str(id: &'static str, long: &'static str, help: &'static str) -> Arg {
    Arg::new(id).long(long).help(help)
}

fn comma_opt(id: &'static str, long: &'static str, help: &'static str) -> Arg {
    Arg::new(id).long(long).action(ArgAction::Append).help(help)
}

fn int_opt(
    id: &'static str,
    long: &'static str,
    default: Option<&'static str>,
    help: &'static str,
) -> Arg {
    let arg = Arg::new(id)
        .long(long)
        .allow_negative_numbers(true)
        .value_parser(clap::value_parser!(CliInt))
        .help(help);
    match default {
        Some(n) => arg.default_value(n).hide_default_value(true),
        None => arg,
    }
}

fn choice_opt(
    id: &'static str,
    long: &'static str,
    values: &'static [&'static str],
    default: Option<&'static str>,
    help: &'static str,
) -> Arg {
    let arg = Arg::new(id)
        .long(long)
        .value_parser(PossibleValuesParser::new(values))
        .help(help);
    match default {
        Some(d) => arg.default_value(d).hide_default_value(true),
        None => arg,
    }
}

fn add_query_args(cmd: Command) -> Command {
    cmd.arg(
        Arg::new("query")
            .required(true)
            .action(ArgAction::Set)
            .num_args(1..)
            .help("Search query terms (pass '--' before a leading-dash query like '-R6')"),
    )
    .arg(int_opt(
        "limit",
        "limit",
        Some("6"),
        "Maximum snippets to print (default: 6)",
    ))
    .arg(
        Arg::new("bias")
            .long("bias")
            .action(ArgAction::Append)
            .value_parser(parse_bias_arg)
            .help(
                "Comma-separated ranking preferences; reorders, never filters \
                 (default: recency, fact, decision, learning, executed, verified, decided, client-stated, or [query] default_bias). \
                 recency, relevance (no preference), an evidence tag, a kind, or scope:<path>",
            ),
    )
    .arg(comma_opt(
        "tag",
        "tag",
        "Filter by comma-separated evidence tags",
    ))
    .arg(comma_opt("kind", "kind", "Filter by comma-separated kinds"))
    .arg(comma_opt(
        "source",
        "source",
        "Filter by comma-separated source prefixes (case-sensitive)",
    ))
    .arg(opt_str("since", "since", SINCE_HELP).allow_hyphen_values(true))
    .arg(opt_str("until", "until", UNTIL_HELP).allow_hyphen_values(true))
    .arg(
        comma_opt(
            "in",
            "in",
            "Keep items in comma-separated [scopes] paths; searches every repo",
        )
        .conflicts_with("repo"),
    )
    .arg(flag("all_repos", "all", "Search across all repos"))
    .arg(opt_str("repo", "repo", "Repo override").conflicts_with("in"))
    .arg(flag(
        "include_history",
        "include-history",
        "Include superseded items",
    ))
    .arg(choice_opt(
        "format",
        "format",
        &["text", "brief", "json"],
        Some("text"),
        "text (default): a header and a snippet per hit; brief: one line per hit; json: one JSON object with each hit's fields, snippet and why it matched",
    ))
}

/// The `sm` parser: the command tree with each single-value option and flag last-wins.
pub fn build_command() -> Command {
    last_wins(command_tree())
}

/// A repeated single-value option or flag keeps its last value, as argparse's `store` and
/// `store_true` did (`--format brief --format json` is json). Appending options collect every
/// value, and a positional given twice stays an error.
fn last_wins(cmd: Command) -> Command {
    cmd.mut_args(|a| {
        let single = matches!(
            a.get_action(),
            ArgAction::Set | ArgAction::SetTrue | ArgAction::SetFalse
        );
        if single && !a.is_positional() {
            let id = a.get_id().clone();
            a.overrides_with(id)
        } else {
            a
        }
    })
    .mut_subcommands(last_wins)
}

fn command_tree() -> Command {
    let mut import_cmd = Command::new("import")
        .about("Import items from files (tasklog, handoff, proposal, automemory, sessions, jsonl, catch-up)")
        .subcommand_required(true)
        .disable_help_subcommand(true);

    for kind in ["tasklog", "handoff", "proposal"] {
        let apply_help = if kind == "proposal" {
            "Write the proposal rows into the store (without it a proposal import only counts them)"
        } else {
            "No effect for this source (only a proposal import needs it); the import writes without it"
        };
        import_cmd = import_cmd.subcommand(
            Command::new(kind)
                .about(format!("Import {kind} items from a file or directory"))
                .arg(
                    Arg::new("path")
                        .required(true)
                        .help("File or directory path to import"),
                )
                .arg(flag(
                    "dry_run",
                    "dry-run",
                    "Print counts per repo and tag without writing",
                ))
                .arg(flag("apply", "apply", apply_help)),
        );
    }

    import_cmd = import_cmd
        .subcommand(
            Command::new("automemory")
                .about("Sync Claude Code memory files (config [automemory] root)")
                .arg(flag(
                    "dry_run",
                    "dry-run",
                    "Print the counts a sync would give; write nothing",
                ))
                .arg(opt_str(
                    "root",
                    "root",
                    "Projects folder (default: [automemory] root)",
                )),
        )
        .subcommand(
            Command::new("sessions")
                .about(
                    "Write one session card per idle Claude Code session with real work and no item",
                )
                .arg(flag(
                    "dry_run",
                    "dry-run",
                    "Print candidate counts by repo; write nothing",
                ))
                .arg(
                    Arg::new("since_days")
                        .long("since-days")
                        .allow_negative_numbers(true)
                        .value_parser(parse_float_arg)
                        .help("Transcripts written in the last N days"),
                )
                .arg(int_opt(
                    "limit",
                    "limit",
                    None,
                    "At most N cards (default [capture] max_per_run)",
                )),
        )
        .subcommand(
            Command::new("jsonl")
                .about("Import an sm export file: new ids added, stored ids kept")
                .arg(
                    Arg::new("path")
                        .required(true)
                        .help("JSONL file that sm export wrote"),
                )
                .arg(flag(
                    "dry_run",
                    "dry-run",
                    "Print the counts an import would give; write nothing",
                )),
        )
        .subcommand(
            Command::new("catch-up")
                .about("Run every import, retirement, backup and prune once")
                .arg(flag("quiet", "quiet", "Print nothing")),
        );

    let hooks_targets: Vec<&'static str> = HOOK_TARGETS.iter().map(|(k, _)| *k).collect();
    let hooks_cmd = Command::new("hooks")
        .about("Print the hook settings a harness needs; writes no file")
        .subcommand_required(true)
        .disable_help_subcommand(true)
        .subcommand(
            Command::new("print")
                .about("Print the JSON fragment to merge into the harness hook file")
                .arg(
                    Arg::new("harness")
                        .required(true)
                        .value_parser(PossibleValuesParser::new(hooks_targets))
                        .help("Harness to print the hook for: claude-code, agy or mcp"),
                ),
        );

    Command::new("sm")
        .about("simple-memory: single-file SQLite + FTS5 CLI memory store")
        .version(env!("CARGO_PKG_VERSION"))
        .disable_version_flag(true)
        .disable_help_subcommand(true)
        .subcommand_required(true)
        .arg(
            Arg::new("version")
                .short('v')
                .long("version")
                .action(ArgAction::Version)
                .help("Print `sm <version>` and exit"),
        )
        .subcommand(
            Command::new("put")
                .about("Store a memory item with an evidence tag")
                .arg(
                    Arg::new("body")
                        .action(ArgAction::Set)
                        .num_args(0..)
                        .help("Memory text to store, as one or more arguments (sm put does not read stdin)"),
                )
                .arg(
                    opt_str(
                        "kind",
                        "kind",
                        "Item kind (fact, decision, learning, episode, task, handoff; default: fact)",
                    )
                    .default_value("fact")
                    .hide_default_value(true),
                )
                .arg(opt_str(
                    "tag",
                    "tag",
                    "Evidence tag (executed, verified, decided, client-stated, derived, assumed, prior, planned)",
                ))
                .arg(opt_str(
                    "evidence",
                    "evidence",
                    "Command, sha, file:line or quote behind the tag",
                ))
                .arg(comma_opt(
                    "refs",
                    "refs",
                    "References (ticket ids, shas, paths), separated by commas or spaces; repeat the flag to add more",
                ))
                .arg(comma_opt(
                    "tags",
                    "tags",
                    "Freeform tags, separated by commas (a space stays inside a tag); repeat the flag to add more",
                ))
                .arg(opt_str(
                    "title",
                    "title",
                    "Optional title (defaults to first line of body)",
                ))
                .arg(opt_str("source", "source", "Optional provenance source"))
                .arg(opt_str(
                    "repo",
                    "repo",
                    "Repo override (defaults to current git repo)",
                ))
                .arg(opt_str("as_of", "as-of", "ISO 8601 timestamp override"))
                .arg(comma_opt(
                    "supersedes",
                    "supersedes",
                    "Old item id(s) this item supersedes, separated by commas or spaces",
                )),
        )
        .subcommand(add_query_args(
            Command::new("query").about(
                "Search memory items (use '--' before a query starting with '-', e.g. sm query -- -R6)",
            ),
        ))
        .subcommand(
            Command::new("show")
                .about("Show full body and provenance of items, in the order given")
                .arg(
                    Arg::new("ids")
                        .required(true)
                        .action(ArgAction::Set)
                        .num_args(1..)
                        .value_name("ID")
                        .help("Item id(s)"),
                )
                .arg(choice_opt(
                    "format",
                    "format",
                    &["text", "json"],
                    Some("text"),
                    "Output format (default: text)",
                )),
        )
        .subcommand(
            Command::new("related")
                .about("Items linked to one item: its supersede chain, shared refs, the same session")
                .arg(Arg::new("id").required(true).help("Item id"))
                .arg(int_opt(
                    "limit",
                    "limit",
                    Some("10"),
                    "Maximum items to print (default: 10)",
                ))
                .arg(choice_opt(
                    "format",
                    "format",
                    &["text", "json"],
                    Some("text"),
                    "Output format (default: text)",
                )),
        )
        .subcommand(
            Command::new("supersede")
                .about("Mark an old item superseded by a new item")
                .arg(Arg::new("old_id").required(true).help("Superseded item id"))
                .arg(Arg::new("new_id").required(true).help("Replacement item id")),
        )
        .subcommand(
            Command::new("retire")
                .about("Retire an active item with a reason")
                .arg(Arg::new("id").required(true).help("Item id to retire"))
                .arg(opt_str(
                    "reason",
                    "reason",
                    "Reason for retiring the item; each comma becomes ; (default: manual)",
                )),
        )
        .subcommand(
            Command::new("amend")
                .about("Create a revised active copy of an item and supersede the old one")
                .long_about(
                    "Create a revised active copy of an item and supersede the old one; \
                     exits 1 with \"No changes to apply\" when every value given matches the item",
                )
                .arg(Arg::new("id").required(true).help("Active item id to amend"))
                .arg(opt_str("repo", "repo", "Replace repo"))
                .arg(opt_str(
                    "kind",
                    "kind",
                    "Replace kind (fact, decision, learning, episode, task, handoff)",
                ))
                .arg(opt_str(
                    "tag",
                    "tag",
                    "Replace evidence tag (executed, verified, decided, client-stated, derived, assumed, prior, planned)",
                ))
                .arg(opt_str("evidence", "evidence", "Replace evidence text"))
                .arg(opt_str("title", "title", "Replace title"))
                .arg(opt_str("body", "body", "Replace body text"))
                .arg(comma_opt(
                    "add_refs",
                    "add-refs",
                    "References to add, separated by commas or spaces",
                ))
                .arg(comma_opt(
                    "remove_refs",
                    "remove-refs",
                    "References to remove, separated by commas or spaces",
                ))
                .arg(comma_opt(
                    "add_tags",
                    "add-tags",
                    "Freeform tags to add, separated by commas (a space stays inside a tag)",
                ))
                .arg(comma_opt(
                    "remove_tags",
                    "remove-tags",
                    "Freeform tags to remove, separated by commas (a space stays inside a tag)",
                ))
                .arg(opt_str("as_of", "as-of", "Replace ISO 8601 timestamp")),
        )
        .subcommand(
            Command::new("list")
                .about("Browse stored memory items, newest first, with filters and pagination")
                .arg(int_opt(
                    "limit",
                    "limit",
                    Some("20"),
                    "Maximum items to print (default: 20)",
                ))
                .arg(int_opt(
                    "offset",
                    "offset",
                    Some("0"),
                    "Number of items to skip (default: 0)",
                ))
                .arg(
                    opt_str(
                        "repo",
                        "repo",
                        "Exact repo override (default: current git repo)",
                    )
                    .conflicts_with_all(["all_repos", "in"]),
                )
                .arg(
                    flag("all_repos", "all", "List across all repos")
                        .conflicts_with_all(["repo", "in"]),
                )
                .arg(
                    comma_opt(
                        "in",
                        "in",
                        "Keep items in comma-separated [scopes] paths; searches every repo",
                    )
                    .conflicts_with_all(["repo", "all_repos"]),
                )
                .arg(comma_opt("kind", "kind", "Filter by comma-separated kinds"))
                .arg(comma_opt(
                    "tag",
                    "tag",
                    "Filter by comma-separated evidence tags",
                ))
                .arg(comma_opt(
                    "source",
                    "source",
                    "Filter by comma-separated source prefixes (case-sensitive)",
                ))
                .arg(opt_str("since", "since", SINCE_HELP).allow_hyphen_values(true))
                .arg(opt_str("until", "until", UNTIL_HELP).allow_hyphen_values(true))
                .arg(
                    choice_opt(
                        "status",
                        "status",
                        &["active", "superseded", "retired", "all"],
                        None,
                        "Filter by status (default: active)",
                    )
                    .conflicts_with("include_history"),
                )
                .arg(
                    flag(
                        "include_history",
                        "include-history",
                        "Include superseded and retired items (same as --status all)",
                    )
                    .conflicts_with("status"),
                )
                .arg(choice_opt(
                    "format",
                    "format",
                    &["brief", "text", "json"],
                    Some("brief"),
                    "brief (default): one line per item; text: a header and a snippet per item; json: one JSON object with the items, total and paging",
                )),
        )
        .subcommand(import_cmd)
        .subcommand(
            Command::new("export")
                .about("Write items as JSONL to stdout, one item per line, sorted by id")
                .arg(flag(
                    "include_history",
                    "include-history",
                    "Include superseded items",
                ))
                .arg(
                    opt_str("repo", "repo", "One repo (default: the current repo)")
                        .conflicts_with("all_repos"),
                )
                .arg(flag("all_repos", "all", "Every repo").conflicts_with("repo")),
        )
        .subcommand(
            Command::new("backup")
                .about("Copy memory.db to backups/memory-<time>-auto.db and check it")
                .arg(int_opt(
                    "keep",
                    "keep",
                    None,
                    "Auto copies to keep (default: [backup] keep)",
                )),
        )
        .subcommand(
            Command::new("hook")
                .about("Harness hook: recall items for the prompt (reads hook JSON on stdin)")
                .arg(
                    Arg::new("event")
                        .required(true)
                        .value_parser(PossibleValuesParser::new(["prompt"]))
                        .help("Hook event"),
                )
                .arg(flag(
                    "agy",
                    "agy",
                    "agy PreInvocation output instead of Claude Code UserPromptSubmit",
                )),
        )
        .subcommand(
            Command::new("doctor")
                .about("Check database integrity and optionally rebuild FTS indexes")
                .arg(flag(
                    "rebuild_fts",
                    "rebuild-fts",
                    "Rebuild FTS5 tables from items",
                ))
                .arg(flag(
                    "backfill_refs",
                    "backfill-refs",
                    "Fill refs each item's text (and an agent put's evidence) names; one transaction",
                ))
                .arg(flag(
                    "dry_run",
                    "dry-run",
                    "With --backfill-refs: count, write nothing",
                ))
                .arg(flag(
                    "imports",
                    "imports",
                    "List task logs, handoffs and Claude Code memory files on disk with no current item (config [upkeep], [automemory])",
                )),
        )
        .subcommand(
            Command::new("upkeep")
                .about("A session's newest handoff supersedes its older ones and the handoff it took up after /clear; --report lists likely duplicates")
                .arg(flag(
                    "dry_run",
                    "dry-run",
                    "Count what would be superseded, write nothing",
                ))
                .arg(flag(
                    "report",
                    "report",
                    "Read-only: same-title groups in one repo, near-duplicate title pairs, stale planned and assumed items",
                ))
                .arg(int_opt(
                    "limit",
                    "limit",
                    Some("50"),
                    "With --report: pairs to print (default: 50)",
                )),
        )
        .subcommand(
            Command::new("stats")
                .about("Store counts, recall use, catch-up runs and backups; writes nothing")
                .arg(
                    Arg::new("days")
                        .long("days")
                        .allow_negative_numbers(true)
                        .value_parser(parse_float_arg)
                        .default_value("7.0")
                        .hide_default_value(true)
                        .help("Log window in days (default: 7)"),
                )
                .arg(choice_opt(
                    "format",
                    "format",
                    &["text", "json"],
                    Some("text"),
                    "Output format (default: text)",
                )),
        )
        .subcommand(
            Command::new("init")
                .about("Create the home, the database and a commented config.toml (never overwrites it)"),
        )
        .subcommand(
            Command::new("config")
                .about("Print the config in effect (defaults plus config.toml) as TOML"),
        )
        .subcommand(hooks_cmd)
        .subcommand(
            Command::new("mcp")
                .about("Serve the memory tools over MCP on stdio (JSON-RPC); logs go to stderr"),
        )
        .subcommand(
            Command::new("update")
                .about("Check for a newer simple-memory release and optionally upgrade")
                .arg(flag(
                    "check",
                    "check",
                    "Check for updates without installing",
                )),
        )
}

/// Parse `args` (without argv[0]) using clap; help and version print to stdout and return
/// `Err(Exit(0))`, parse errors print to stderr and return `Err(Exit(2))`.
pub fn parse_args(args: &[String], out: &mut CliOut) -> Result<ArgMatches, Exit> {
    let argv = std::iter::once("sm").chain(args.iter().map(String::as_str));
    match build_command().try_get_matches_from(argv) {
        Ok(m) => Ok(m),
        Err(err) => {
            let text = err.to_string();
            match err.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
                    let _ = out.write(&text);
                    Err(Exit(0))
                }
                _ => {
                    let _ = out.ewrite(&text);
                    Err(Exit(2))
                }
            }
        }
    }
}

pub(crate) fn str_arg<'a>(m: &'a ArgMatches, id: &str) -> &'a str {
    m.get_one::<String>(id).map(String::as_str).unwrap_or("")
}

pub(crate) fn opt_str_arg<'a>(m: &'a ArgMatches, id: &str) -> Option<&'a str> {
    m.get_one::<String>(id).map(String::as_str)
}

pub(crate) fn bool_arg(m: &ArgMatches, id: &str) -> bool {
    m.get_flag(id)
}

pub(crate) fn int_arg<'a>(m: &'a ArgMatches, id: &str) -> &'a CliInt {
    m.get_one::<CliInt>(id)
        .unwrap_or_else(|| panic!("missing required/defaulted int arg {id}"))
}

pub(crate) fn opt_int_arg<'a>(m: &'a ArgMatches, id: &str) -> Option<&'a CliInt> {
    m.get_one::<CliInt>(id)
}

pub(crate) fn float_arg(m: &ArgMatches, id: &str) -> f64 {
    *m.get_one::<f64>(id)
        .unwrap_or_else(|| panic!("missing defaulted float arg {id}"))
}

pub(crate) fn opt_float_arg(m: &ArgMatches, id: &str) -> Option<f64> {
    m.get_one::<f64>(id).copied()
}

pub(crate) fn str_list_arg(m: &ArgMatches, id: &str) -> Vec<String> {
    m.get_many::<String>(id)
        .map(|xs| xs.cloned().collect())
        .unwrap_or_default()
}

pub(crate) fn comma_arg(m: &ArgMatches, id: &str) -> String {
    m.get_many::<String>(id)
        .map(|xs| xs.map(String::as_str).collect::<Vec<_>>().join(","))
        .unwrap_or_default()
}

pub(crate) fn opt_comma_arg(m: &ArgMatches, id: &str) -> Option<String> {
    m.get_many::<String>(id)
        .map(|xs| xs.map(String::as_str).collect::<Vec<_>>().join(","))
}

#[cfg(test)]
#[path = "args_tests.rs"]
mod args_tests;
