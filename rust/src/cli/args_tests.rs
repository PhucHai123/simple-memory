//! One case per CLI flag, positional, default, mutual-exclusion constraint, and error path.

use super::*;
use crate::cli::CliOut;

fn ok(argv: &[&str]) -> ArgMatches {
    let args: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
    let mut out = CliOut::capture();
    parse_args(&args, &mut out).unwrap_or_else(|e| {
        let (o, err) = out.captured();
        panic!("expected parse ok for {argv:?}, got {e:?}\nstdout: {o}\nstderr: {err}");
    })
}

fn fail(argv: &[&str]) -> (i32, String, String) {
    let args: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
    let mut out = CliOut::capture();
    let Exit(code) =
        parse_args(&args, &mut out).expect_err(&format!("expected parse exit for {argv:?}"));
    let (stdout, stderr) = out.captured();
    (code, stdout, stderr)
}

#[test]
fn clap_command_tree_passes_debug_assert() {
    build_command().debug_assert();
}

#[test]
fn root_version_help_and_errors() {
    for flag in ["-v", "--version"] {
        let (code, out, err) = fail(&[flag]);
        assert_eq!((code, out.as_str(), err.as_str()), (0, "sm 0.9.0\n", ""));
    }
    for flag in ["-h", "--help"] {
        let (code, out, err) = fail(&[flag]);
        assert_eq!((code, err.as_str()), (0, ""));
        assert!(out.contains("simple-memory: single-file SQLite + FTS5 CLI memory store"));
    }
    let (code, out, err) = fail(&[]);
    assert_eq!((code, out.as_str()), (2, ""));
    assert!(!err.is_empty());

    let (code, _, err) = fail(&["frobnicate"]);
    assert_eq!(code, 2);
    assert!(err.contains("frobnicate"), "{err}");

    let (code, _, err) = fail(&["--zz", "list"]);
    assert_eq!(code, 2);
    assert!(err.contains("--zz"), "{err}");
}

#[test]
fn cli_int_parses_normal_negative_bigint_and_rejects_bad() {
    assert_eq!(
        "007".parse::<CliInt>().unwrap(),
        CliInt {
            text: "7".into(),
            value: 7
        }
    );
    assert_eq!(
        "-0".parse::<CliInt>().unwrap(),
        CliInt {
            text: "0".into(),
            value: 0
        }
    );
    assert_eq!(
        "-42".parse::<CliInt>().unwrap(),
        CliInt {
            text: "-42".into(),
            value: -42
        }
    );
    assert_eq!(
        "99999999999999999999".parse::<CliInt>().unwrap(),
        CliInt {
            text: "99999999999999999999".into(),
            value: i64::MAX
        }
    );
    assert_eq!(
        "-99999999999999999999".parse::<CliInt>().unwrap(),
        CliInt {
            text: "-99999999999999999999".into(),
            value: i64::MIN
        }
    );
    assert!("abc".parse::<CliInt>().is_err());
    assert!("".parse::<CliInt>().is_err());
    assert!("1.5".parse::<CliInt>().is_err());
}

#[test]
fn put_flags_defaults_and_errors() {
    let top = ok(&["put"]);
    let m = top.subcommand_matches("put").unwrap();
    assert!(str_list_arg(m, "body").is_empty());
    assert_eq!(str_arg(m, "kind"), "fact");
    assert_eq!(str_arg(m, "tag"), "");
    assert_eq!(str_arg(m, "evidence"), "");
    assert_eq!(comma_arg(m, "refs"), "");
    assert_eq!(comma_arg(m, "tags"), "");
    assert_eq!(str_arg(m, "title"), "");
    assert_eq!(str_arg(m, "source"), "");
    assert_eq!(str_arg(m, "repo"), "");
    assert_eq!(str_arg(m, "as_of"), "");
    assert_eq!(comma_arg(m, "supersedes"), "");

    let top = ok(&[
        "put",
        "--kind",
        "decision",
        "--tag",
        "decided",
        "--evidence",
        "run 1",
        "--refs",
        "A-1",
        "--refs",
        "B-2",
        "--tags",
        "t1, t2",
        "--tags",
        "t3",
        "--title",
        "My title",
        "--source",
        "agent:cli",
        "--repo",
        "alpha",
        "--as-of",
        "2026-11-01",
        "--supersedes",
        "m_1",
        "--supersedes",
        "m_2",
        "hello",
        "world",
    ]);
    let m = top.subcommand_matches("put").unwrap();
    assert_eq!(str_list_arg(m, "body"), vec!["hello", "world"]);
    assert_eq!(str_arg(m, "kind"), "decision");
    assert_eq!(str_arg(m, "tag"), "decided");
    assert_eq!(str_arg(m, "evidence"), "run 1");
    assert_eq!(comma_arg(m, "refs"), "A-1,B-2");
    assert_eq!(comma_arg(m, "tags"), "t1, t2,t3");
    assert_eq!(str_arg(m, "title"), "My title");
    assert_eq!(str_arg(m, "source"), "agent:cli");
    assert_eq!(str_arg(m, "repo"), "alpha");
    assert_eq!(str_arg(m, "as_of"), "2026-11-01");
    assert_eq!(comma_arg(m, "supersedes"), "m_1,m_2");

    // Bare "-" is accepted as body so cli::put emits the stdin hint error.
    let dash = ok(&["put", "--tag", "decided", "-"]);
    assert_eq!(
        str_list_arg(dash.subcommand_matches("put").unwrap(), "body"),
        vec!["-"]
    );

    // Extra positional after flags and unknown option both exit 2.
    assert_eq!(fail(&["put", "a", "--tag", "decided", "b"]).0, 2);
    assert_eq!(fail(&["put", "--bogus", "x"]).0, 2);
}

#[test]
fn query_flags_defaults_mutex_and_errors() {
    let top = ok(&["query", "alpha", "beta"]);
    let m = top.subcommand_matches("query").unwrap();
    assert_eq!(str_list_arg(m, "query"), vec!["alpha", "beta"]);
    assert_eq!(
        int_arg(m, "limit").value,
        crate::core::rank::DEFAULT_QUERY_LIMIT
    );
    assert!(m.get_many::<String>("bias").is_none());
    assert_eq!(comma_arg(m, "tag"), "");
    assert_eq!(comma_arg(m, "kind"), "");
    assert_eq!(comma_arg(m, "source"), "");
    assert_eq!(str_arg(m, "since"), "");
    assert_eq!(str_arg(m, "until"), "");
    assert_eq!(comma_arg(m, "in"), "");
    assert!(!bool_arg(m, "all_repos"));
    assert_eq!(str_arg(m, "repo"), "");
    assert!(!bool_arg(m, "include_history"));
    assert_eq!(str_arg(m, "format"), "text");

    let top = ok(&[
        "query",
        "--limit",
        "-1",
        "--bias",
        "recency",
        "--bias",
        "task",
        "--tag",
        "executed",
        "--tag",
        "verified",
        "--kind",
        "fact",
        "--kind",
        "decision",
        "--source",
        "task:",
        "--source",
        "session:",
        "--since",
        "7d",
        "--until",
        "2026-11-01",
        "--in",
        "org/a",
        "--in",
        "org/b",
        "--all",
        "--include-history",
        "--format",
        "json",
        "--",
        "-R6",
    ]);
    let m = top.subcommand_matches("query").unwrap();
    assert_eq!(str_list_arg(m, "query"), vec!["-R6"]);
    assert_eq!(int_arg(m, "limit").value, -1);
    assert_eq!(comma_arg(m, "bias"), "recency,task");
    assert_eq!(comma_arg(m, "tag"), "executed,verified");
    assert_eq!(comma_arg(m, "kind"), "fact,decision");
    assert_eq!(comma_arg(m, "source"), "task:,session:");
    assert_eq!(str_arg(m, "since"), "7d");
    assert_eq!(str_arg(m, "until"), "2026-11-01");
    assert_eq!(comma_arg(m, "in"), "org/a,org/b");
    assert!(bool_arg(m, "all_repos"));
    assert!(bool_arg(m, "include_history"));
    assert_eq!(str_arg(m, "format"), "json");

    // Empty and comma-only --bias parse cleanly for config fallback handling.
    let empty_bias = ok(&["query", "x", "--bias", ""]);
    assert_eq!(
        comma_arg(empty_bias.subcommand_matches("query").unwrap(), "bias"),
        ""
    );
    let comma_bias = ok(&["query", "x", "--bias", ",,"]);
    assert_eq!(
        comma_arg(comma_bias.subcommand_matches("query").unwrap(), "bias"),
        ",,"
    );

    let repo_ok = ok(&[
        "query", "x", "--repo", "alpha", "--since", "-7d", "--format", "brief",
    ]);
    let rm = repo_ok.subcommand_matches("query").unwrap();
    assert_eq!(str_arg(rm, "repo"), "alpha");
    assert_eq!(str_arg(rm, "since"), "-7d");
    assert_eq!(str_arg(rm, "format"), "brief");

    // Error paths: missing query, -term, mutex, bad bias, bad int, bad format, unknown flag.
    assert_eq!(fail(&["query"]).0, 2);
    assert_eq!(fail(&["query", "pool", "-staging"]).0, 2);
    assert_eq!(fail(&["query", "x", "--in", "a", "--repo", "b"]).0, 2);
    let (code, _, err) = fail(&["query", "x", "--bias", "bogus"]);
    assert_eq!(code, 2);
    assert!(err.contains("Invalid bias 'bogus'"), "{err}");
    assert_eq!(fail(&["query", "x", "--limit", "abc"]).0, 2);
    assert_eq!(fail(&["query", "x", "--format", "xml"]).0, 2);
    assert_eq!(fail(&["query", "x", "--recent"]).0, 2);
}

#[test]
fn show_related_supersede_retire_flags_and_errors() {
    let m = ok(&["show", "m_1", "m_2", "--format", "json"]);
    let sm = m.subcommand_matches("show").unwrap();
    assert_eq!(str_list_arg(sm, "ids"), vec!["m_1", "m_2"]);
    assert_eq!(str_arg(sm, "format"), "json");
    assert_eq!(fail(&["show"]).0, 2);
    assert_eq!(fail(&["show", "m_1", "--format", "yaml"]).0, 2);

    let m = ok(&["related", "m_1"]);
    let rm = m.subcommand_matches("related").unwrap();
    assert_eq!(str_arg(rm, "id"), "m_1");
    assert_eq!(int_arg(rm, "limit").value, 10);
    assert_eq!(str_arg(rm, "format"), "text");
    let m = ok(&["related", "m_1", "--limit", "5", "--format", "json"]);
    let rm = m.subcommand_matches("related").unwrap();
    assert_eq!(int_arg(rm, "limit").value, 5);
    assert_eq!(str_arg(rm, "format"), "json");
    assert_eq!(fail(&["related"]).0, 2);
    assert_eq!(fail(&["related", "m_1", "--limit", "x"]).0, 2);

    let m = ok(&["supersede", "m_old", "m_new"]);
    let sp = m.subcommand_matches("supersede").unwrap();
    assert_eq!(
        (str_arg(sp, "old_id"), str_arg(sp, "new_id")),
        ("m_old", "m_new")
    );
    assert_eq!(fail(&["supersede", "m_old"]).0, 2);
    assert_eq!(fail(&["supersede", "m_old", "m_new", "extra"]).0, 2);

    let m = ok(&["retire", "m_1"]);
    let rt = m.subcommand_matches("retire").unwrap();
    assert_eq!((str_arg(rt, "id"), str_arg(rt, "reason")), ("m_1", ""));
    let m = ok(&["retire", "m_1", "--reason", "obsolete"]);
    let rt = m.subcommand_matches("retire").unwrap();
    assert_eq!(str_arg(rt, "reason"), "obsolete");
    assert_eq!(fail(&["retire"]).0, 2);
}

#[test]
fn amend_flags_defaults_and_errors() {
    let top = ok(&["amend", "m_1"]);
    let m = top.subcommand_matches("amend").unwrap();
    assert_eq!(str_arg(m, "id"), "m_1");
    for k in ["repo", "kind", "tag", "evidence", "title", "body", "as_of"] {
        assert_eq!(opt_str_arg(m, k), None, "{k}");
    }
    for k in ["add_refs", "remove_refs", "add_tags", "remove_tags"] {
        assert_eq!(opt_comma_arg(m, k), None, "{k}");
    }

    let top = ok(&[
        "amend",
        "m_1",
        "--repo",
        "beta",
        "--kind",
        "learning",
        "--tag",
        "verified",
        "--evidence",
        "e1",
        "--title",
        "T",
        "--body",
        "B",
        "--add-refs",
        "R1",
        "--add-refs",
        "R2",
        "--remove-refs",
        "R0",
        "--add-tags",
        "a",
        "--add-tags",
        "b",
        "--remove-tags",
        "old",
        "--as-of",
        "2026-11-02",
    ]);
    let m = top.subcommand_matches("amend").unwrap();
    assert_eq!(opt_str_arg(m, "repo"), Some("beta"));
    assert_eq!(opt_str_arg(m, "kind"), Some("learning"));
    assert_eq!(opt_str_arg(m, "tag"), Some("verified"));
    assert_eq!(opt_str_arg(m, "evidence"), Some("e1"));
    assert_eq!(opt_str_arg(m, "title"), Some("T"));
    assert_eq!(opt_str_arg(m, "body"), Some("B"));
    assert_eq!(opt_comma_arg(m, "add_refs").as_deref(), Some("R1,R2"));
    assert_eq!(opt_comma_arg(m, "remove_refs").as_deref(), Some("R0"));
    assert_eq!(opt_comma_arg(m, "add_tags").as_deref(), Some("a,b"));
    assert_eq!(opt_comma_arg(m, "remove_tags").as_deref(), Some("old"));
    assert_eq!(opt_str_arg(m, "as_of"), Some("2026-11-02"));

    assert_eq!(fail(&["amend"]).0, 2);
    assert_eq!(fail(&["amend", "m_1", "--text", "x"]).0, 2);
}

#[test]
fn list_flags_defaults_mutex_and_errors() {
    let top = ok(&["list"]);
    let m = top.subcommand_matches("list").unwrap();
    assert_eq!(
        int_arg(m, "limit").value,
        crate::service::list::DEFAULT_LIST_LIMIT
    );
    assert_eq!(int_arg(m, "offset").value, 0);
    assert_eq!(str_arg(m, "repo"), "");
    assert!(!bool_arg(m, "all_repos"));
    assert_eq!(comma_arg(m, "in"), "");
    assert_eq!(opt_str_arg(m, "status"), None);
    assert!(!bool_arg(m, "include_history"));
    assert_eq!(str_arg(m, "format"), "brief");

    let top = ok(&[
        "list",
        "--limit",
        "99999999999999999999",
        "--offset",
        "-1",
        "--in",
        "a",
        "--in",
        "b",
        "--kind",
        "task",
        "--tag",
        "planned",
        "--source",
        "task:",
        "--since",
        "2026-01-01",
        "--until",
        "2026-12-31",
        "--status",
        "retired",
        "--format",
        "text",
    ]);
    let m = top.subcommand_matches("list").unwrap();
    assert_eq!(int_arg(m, "limit").value, i64::MAX);
    assert_eq!(int_arg(m, "offset").value, -1);
    assert_eq!(comma_arg(m, "in"), "a,b");
    assert_eq!(comma_arg(m, "kind"), "task");
    assert_eq!(comma_arg(m, "tag"), "planned");
    assert_eq!(comma_arg(m, "source"), "task:");
    assert_eq!(str_arg(m, "since"), "2026-01-01");
    assert_eq!(str_arg(m, "until"), "2026-12-31");
    assert_eq!(opt_str_arg(m, "status"), Some("retired"));
    assert_eq!(str_arg(m, "format"), "text");

    assert_eq!(fail(&["list", "--repo", "a", "--all"]).0, 2);
    assert_eq!(fail(&["list", "--repo", "a", "--in", "b"]).0, 2);
    assert_eq!(fail(&["list", "--all", "--in", "b"]).0, 2);
    assert_eq!(
        fail(&["list", "--status", "active", "--include-history"]).0,
        2
    );
    assert_eq!(fail(&["list", "--status", "gone"]).0, 2);
    assert_eq!(fail(&["list", "--format", "xml"]).0, 2);
}

#[test]
fn import_subcommands_flags_and_errors() {
    assert_eq!(fail(&["import"]).0, 2);
    assert_eq!(fail(&["import", "unknown"]).0, 2);

    for kind in ["tasklog", "handoff", "proposal"] {
        let top = ok(&["import", kind, "/tmp/p", "--dry-run", "--apply"]);
        let imp = top.subcommand_matches("import").unwrap();
        let m = imp.subcommand_matches(kind).unwrap();
        assert_eq!(str_arg(m, "path"), "/tmp/p");
        assert!(bool_arg(m, "dry_run"));
        assert!(bool_arg(m, "apply"));
        assert_eq!(fail(&["import", kind]).0, 2);
        assert_eq!(fail(&["import", kind, "p", "extra"]).0, 2);
    }

    let top = ok(&["import", "automemory", "--dry-run", "--root", "/tmp/r"]);
    let m = top
        .subcommand_matches("import")
        .unwrap()
        .subcommand_matches("automemory")
        .unwrap();
    assert!(bool_arg(m, "dry_run"));
    assert_eq!(opt_str_arg(m, "root"), Some("/tmp/r"));

    let top = ok(&[
        "import",
        "sessions",
        "--dry-run",
        "--since-days",
        "3.5",
        "--limit",
        "10",
    ]);
    let m = top
        .subcommand_matches("import")
        .unwrap()
        .subcommand_matches("sessions")
        .unwrap();
    assert!(bool_arg(m, "dry_run"));
    assert_eq!(opt_float_arg(m, "since_days"), Some(3.5));
    assert_eq!(opt_int_arg(m, "limit").map(|i| i.value), Some(10));
    assert_eq!(fail(&["import", "sessions", "--since-days", "abc"]).0, 2);
    assert_eq!(fail(&["import", "sessions", "--limit", "abc"]).0, 2);

    let top = ok(&["import", "jsonl", "/tmp/in.jsonl", "--dry-run"]);
    let m = top
        .subcommand_matches("import")
        .unwrap()
        .subcommand_matches("jsonl")
        .unwrap();
    assert_eq!(str_arg(m, "path"), "/tmp/in.jsonl");
    assert!(bool_arg(m, "dry_run"));
    assert_eq!(fail(&["import", "jsonl"]).0, 2);

    let top = ok(&["import", "catch-up", "--quiet"]);
    let m = top
        .subcommand_matches("import")
        .unwrap()
        .subcommand_matches("catch-up")
        .unwrap();
    assert!(bool_arg(m, "quiet"));
}

#[test]
fn export_backup_hook_doctor_upkeep_stats_setup_mcp_update() {
    let top = ok(&["export", "--include-history", "--repo", "alpha"]);
    let m = top.subcommand_matches("export").unwrap();
    assert!(bool_arg(m, "include_history"));
    assert_eq!(str_arg(m, "repo"), "alpha");
    assert!(!bool_arg(m, "all_repos"));
    assert_eq!(fail(&["export", "--repo", "a", "--all"]).0, 2);

    let top = ok(&["backup"]);
    assert!(opt_int_arg(top.subcommand_matches("backup").unwrap(), "keep").is_none());
    let top = ok(&["backup", "--keep", "5"]);
    assert_eq!(
        opt_int_arg(top.subcommand_matches("backup").unwrap(), "keep")
            .unwrap()
            .value,
        5
    );
    assert_eq!(fail(&["backup", "--keep", "x"]).0, 2);

    let top = ok(&["hook", "prompt", "--agy"]);
    let m = top.subcommand_matches("hook").unwrap();
    assert_eq!(str_arg(m, "event"), "prompt");
    assert!(bool_arg(m, "agy"));
    assert_eq!(fail(&["hook"]).0, 2);
    assert_eq!(fail(&["hook", "nothing"]).0, 2);

    let top = ok(&[
        "doctor",
        "--rebuild-fts",
        "--backfill-refs",
        "--dry-run",
        "--imports",
    ]);
    let m = top.subcommand_matches("doctor").unwrap();
    assert!(bool_arg(m, "rebuild_fts"));
    assert!(bool_arg(m, "backfill_refs"));
    assert!(bool_arg(m, "dry_run"));
    assert!(bool_arg(m, "imports"));

    let top = ok(&["upkeep", "--dry-run", "--report", "--limit", "12"]);
    let m = top.subcommand_matches("upkeep").unwrap();
    assert!(bool_arg(m, "dry_run"));
    assert!(bool_arg(m, "report"));
    assert_eq!(int_arg(m, "limit").value, 12);
    assert_eq!(fail(&["upkeep", "--limit", "nope"]).0, 2);

    let top = ok(&["stats"]);
    let m = top.subcommand_matches("stats").unwrap();
    assert_eq!(float_arg(m, "days"), 7.0);
    assert_eq!(str_arg(m, "format"), "text");
    let top = ok(&["stats", "--days", "-1.5", "--format", "json"]);
    let m = top.subcommand_matches("stats").unwrap();
    assert_eq!(float_arg(m, "days"), -1.5);
    assert_eq!(str_arg(m, "format"), "json");
    assert!(
        float_arg(
            ok(&["stats", "--days", "inf"])
                .subcommand_matches("stats")
                .unwrap(),
            "days"
        )
        .is_infinite()
    );
    assert!(
        float_arg(
            ok(&["stats", "--days", "nan"])
                .subcommand_matches("stats")
                .unwrap(),
            "days"
        )
        .is_nan()
    );
    assert_eq!(fail(&["stats", "--days", "x"]).0, 2);
    assert_eq!(fail(&["stats", "--format", "xml"]).0, 2);

    for cmd in ["init", "config", "mcp"] {
        assert!(ok(&[cmd]).subcommand_matches(cmd).is_some());
        assert_eq!(fail(&[cmd, "extra"]).0, 2);
    }

    assert_eq!(fail(&["hooks"]).0, 2);
    assert_eq!(fail(&["hooks", "print"]).0, 2);
    for target in ["claude-code", "agy", "mcp"] {
        let top = ok(&["hooks", "print", target]);
        let m = top
            .subcommand_matches("hooks")
            .unwrap()
            .subcommand_matches("print")
            .unwrap();
        assert_eq!(str_arg(m, "harness"), target);
    }
    assert_eq!(fail(&["hooks", "print", "nothing"]).0, 2);

    let top = ok(&["update", "--check"]);
    assert!(bool_arg(top.subcommand_matches("update").unwrap(), "check"));
    assert_eq!(fail(&["update", "extra"]).0, 2);
}

#[test]
fn a_repeated_single_value_option_or_flag_is_last_wins() {
    // argparse's store and store_true: the last occurrence wins, as in 0.7.0.
    let top = ok(&[
        "query",
        "alpha",
        "--format",
        "brief",
        "--format",
        "json",
        "--limit",
        "1",
        "--limit",
        "2",
        "--repo",
        "a",
        "--repo",
        "r",
        "--since",
        "1d",
        "--since",
        "2d",
        "--all",
        "--all",
        "--include-history",
        "--include-history",
    ]);
    let m = top.subcommand_matches("query").unwrap();
    assert_eq!(str_arg(m, "format"), "json");
    assert_eq!(int_arg(m, "limit").value, 2);
    assert_eq!(str_arg(m, "repo"), "r");
    assert_eq!(str_arg(m, "since"), "2d");
    assert!(bool_arg(m, "all_repos"));
    assert!(bool_arg(m, "include_history"));

    let top = ok(&["list", "--format", "text", "--format", "json"]);
    let m = top.subcommand_matches("list").unwrap();
    assert_eq!(str_arg(m, "format"), "json");
    let top = ok(&["put", "--tag", "decided", "--tag", "executed", "x"]);
    assert_eq!(
        str_arg(top.subcommand_matches("put").unwrap(), "tag"),
        "executed"
    );
    let top = ok(&["stats", "--days", "1", "--days", "2"]);
    assert_eq!(
        top.subcommand_matches("stats")
            .unwrap()
            .get_one::<f64>("days"),
        Some(&2.0)
    );
    // appending options still collect every value
    let top = ok(&["query", "a", "--tag", "executed", "--tag", "verified"]);
    let m = top.subcommand_matches("query").unwrap();
    assert_eq!(comma_arg(m, "tag"), "executed,verified");
}

#[test]
fn a_positional_given_twice_and_python_only_number_forms_stay_refused() {
    // argparse: "unrecognized arguments: beta"; clap names the positional instead.
    let (code, _, err) = fail(&["query", "alpha", "--repo", "r", "beta"]);
    assert_eq!(code, 2, "{err}");
    // Python's int() took `1_0` and non-ASCII digits; sm 0.8.0 does not.
    for n in ["1_0", "\u{0661}"] {
        let (code, _, err) = fail(&["query", "alpha", "--limit", n]);
        assert_eq!(code, 2, "{n}: {err}");
        let (code, _, err) = fail(&["stats", "--days", n]);
        assert_eq!(code, 2, "{n}: {err}");
    }
}
