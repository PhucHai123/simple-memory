//! The `list` command with its brief, text, and JSON formatters.

use clap::ArgMatches;

use crate::cli::CliOut;
use crate::cli::args::{bool_arg, comma_arg, int_arg, opt_str_arg, str_arg};
use crate::cli::query::{MAX_TOTAL_CHARS, brief_line, item_header, shlex_quote, text_caps};
use crate::core::rank::match_snippet;
use crate::error::SmError;
use crate::py::value::PyValue;
use crate::service::list::{
    DEFAULT_LIST_LIMIT, ListArgs, ListPage, list_json, list_next_cmds, run_list,
};
use crate::service::query::{StrList, item_text, split_list};
use crate::service::usage::log_usage;
use crate::sources::s;
use crate::store::search::StatusFilter;

fn list_filter_flags(m: &ArgMatches) -> Vec<String> {
    let mut flags: Vec<String> = Vec::new();
    for (flag, dest) in [("--kind", "kind"), ("--tag", "tag")] {
        let raw = comma_arg(m, dest);
        let vals = split_list(StrList::Str(&raw));
        if !vals.is_empty() {
            flags.extend([flag.to_string(), vals.join(",")]);
        }
    }
    let raw_src = comma_arg(m, "source");
    let sources = split_list(StrList::Str(&raw_src));
    if !sources.is_empty() {
        flags.extend(["--source".to_string(), shlex_quote(&sources.join(","))]);
    }
    for (flag, dest) in [("--since", "since"), ("--until", "until")] {
        let val = str_arg(m, dest);
        if !val.is_empty() {
            flags.extend([flag.to_string(), shlex_quote(val)]);
        }
    }
    if let Some(st) = opt_str_arg(m, "status") {
        flags.extend(["--status".to_string(), st.to_string()]);
    } else if bool_arg(m, "include_history") {
        flags.push("--include-history".to_string());
    }
    flags
}

fn format_other_repos_hint(other_repos: &[(String, i64)], m: &ArgMatches) -> Option<String> {
    if other_repos.is_empty() {
        return None;
    }
    let counts = other_repos
        .iter()
        .map(|(r, n)| format!("{r}={n}"))
        .collect::<Vec<_>>()
        .join(" ");
    let mut cmd = vec!["sm list --all".to_string()];
    cmd.extend(list_filter_flags(m));
    Some(format!("other repos: {counts} -> {}", cmd.join(" ")))
}

fn list_flags(m: &ArgMatches, next_offset: i128, page: &ListPage) -> Vec<String> {
    let mut flags: Vec<String> = Vec::new();
    let repo = str_arg(m, "repo");
    let raw_in = comma_arg(m, "in");
    let paths = split_list(StrList::Str(&raw_in));
    if !paths.is_empty() {
        flags.extend(["--in".to_string(), paths.join(",")]);
    } else if bool_arg(m, "all_repos") {
        flags.push("--all".to_string());
    } else if !repo.is_empty() {
        flags.extend(["--repo".to_string(), shlex_quote(repo)]);
    }
    flags.extend(list_filter_flags(m));
    let format = str_arg(m, "format");
    if format != "brief" {
        flags.extend(["--format".to_string(), format.to_string()]);
    }
    if page.limit != DEFAULT_LIST_LIMIT {
        flags.extend(["--limit".to_string(), page.limit.to_string()]);
    }
    flags.extend(["--offset".to_string(), next_offset.to_string()]);
    flags
}

fn footer_lines(page: &ListPage, m: &ArgMatches) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let shown_end = page.offset as i128 + page.items.len() as i128;
    if shown_end < page.total as i128 {
        let remaining = page.total as i128 - shown_end;
        let flags = list_flags(m, shown_end, page);
        lines.push(format!(
            "more: {remaining} remaining (showing {}-{} of {}) -> sm list {}",
            page.offset as i128 + 1,
            shown_end,
            page.total,
            flags.join(" ")
        ));
    }
    let nxt = list_next_cmds(page);
    if !nxt.is_empty() {
        lines.push(format!("next: {}", nxt.join("; ")));
    }
    lines
}

pub fn format_list_brief(page: &ListPage, footer: &[String]) -> String {
    let mut lines: Vec<String> = page
        .items
        .iter()
        .enumerate()
        .map(|(i, it)| brief_line(it, page.offset as i128 + i as i128 + 1))
        .collect();
    lines.extend(footer.iter().cloned());
    lines.join("\n")
}

/// One block per item; items and footer stay inside MAX_TOTAL_CHARS, each text keeping at least
/// min(len, MIN_TEXT_CHARS).
pub fn format_list_text(page: &ListPage, footer: &[String]) -> String {
    let headers: Vec<String> = page
        .items
        .iter()
        .enumerate()
        .map(|(i, it)| item_header(it, page.offset as i128 + i as i128 + 1, None))
        .collect();
    let texts: Vec<String> = page.items.iter().map(item_text).collect();
    let caps = text_caps(&headers, &texts, footer, MAX_TOTAL_CHARS);
    let mut blocks: Vec<String> = Vec::new();
    for ((header, text), &cap) in headers.iter().zip(&texts).zip(&caps) {
        let snippet = match_snippet(text, &[], &[], cap);
        blocks.push(format!("{header}\n  {snippet}"));
    }
    blocks.extend(footer.iter().cloned());
    blocks.join("\n")
}

fn print_list(page: &ListPage, m: &ArgMatches, out: &mut CliOut) -> Result<(), SmError> {
    let format = str_arg(m, "format");
    if format == "json" {
        return out.print(&super::json_compact_spaced(&list_json(page)));
    }
    let footer = footer_lines(page, m);
    if page.items.is_empty() && footer.is_empty() {
        return Ok(());
    }
    let text = if format == "text" {
        format_list_text(page, &footer)
    } else {
        format_list_brief(page, &footer)
    };
    out.print(&text)
}

pub fn run(m: &ArgMatches, out: &mut CliOut) -> Result<i32, SmError> {
    let status = match opt_str_arg(m, "status") {
        Some("active") => StatusFilter::Active,
        Some("superseded") => StatusFilter::Superseded,
        Some("retired") => StatusFilter::Retired,
        Some("all") => StatusFilter::All,
        Some(other) => return Err(SmError::value(format!("Invalid status '{other}'"))),
        None if bool_arg(m, "include_history") => StatusFilter::All,
        None => StatusFilter::Active,
    };
    let limit = int_arg(m, "limit");
    let offset = int_arg(m, "offset");
    let scopes = comma_arg(m, "in");
    let kinds = comma_arg(m, "kind");
    let tags = comma_arg(m, "tag");
    let sources = comma_arg(m, "source");
    let a = ListArgs {
        limit: limit.value,
        offset: offset.value,
        repo: str_arg(m, "repo"),
        all_repos: bool_arg(m, "all_repos"),
        scopes: StrList::Str(&scopes),
        kinds: StrList::Str(&kinds),
        tags: StrList::Str(&tags),
        sources: StrList::Str(&sources),
        since: str_arg(m, "since"),
        until: str_arg(m, "until"),
        status,
        ..Default::default()
    };
    let page = match run_list(&a) {
        Err(e) if e.class == crate::config::UNKNOWN_SCOPE => {
            out.eprint(&e.msg)?;
            return Ok(2);
        }
        r => r?,
    };
    print_list(&page, m, out)?;
    if page.total == 0
        && !page.all_repos
        && page.scopes.is_empty()
        && str_arg(m, "format") != "json"
        && let Some(hint) = format_other_repos_hint(&page.other_repos, m)
    {
        out.print(&hint)?;
    } else if page.total == 0 {
        let matching = if list_filter_flags(m).is_empty() {
            ""
        } else {
            " match the filters"
        };
        let scope = if !page.scopes.is_empty() {
            format!("scope {}", page.scopes.join(","))
        } else if page.all_repos {
            "any repo".to_string()
        } else {
            format!("repo {}", page.repo.as_deref().unwrap_or_default())
        };
        out.eprint(&format!("no items{matching} in {scope}"))?;
    } else if page.items.is_empty() {
        let plural = if page.total == 1 { "" } else { "s" };
        out.eprint(&format!(
            "offset {} is past the end ({} item{plural})",
            page.offset, page.total
        ))?;
    }
    let ids: Vec<String> = page.items.iter().map(|it| it.id.clone()).collect();
    let flags = PyValue::Dict(vec![
        (s("kind"), s(&kinds)),
        (s("tag"), s(&tags)),
        (s("source"), s(&sources)),
        (s("since"), s(str_arg(m, "since"))),
        (s("until"), s(str_arg(m, "until"))),
        (s("status"), s(page.status.as_str())),
        (s("format"), s(str_arg(m, "format"))),
        (s("limit"), PyValue::Int(limit.text.clone())),
        (s("offset"), PyValue::Int(offset.text.clone())),
        (s("all"), PyValue::Bool(bool_arg(m, "all_repos"))),
    ]);
    log_usage("list", &ids, page.repo.as_deref(), Some(&flags), None)?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::item::Item;

    #[test]
    fn other_repos_hint_formats_counts_or_none() {
        let ns_plain = parse(&["list", "--repo", "anvil"]);
        assert_eq!(format_other_repos_hint(&[], &ns_plain), None);
        assert_eq!(
            format_other_repos_hint(&[("beta".into(), 3), ("global".into(), 1)], &ns_plain),
            Some("other repos: beta=3 global=1 -> sm list --all".into())
        );
        let ns_filtered = parse(&[
            "list", "--repo", "anvil", "--kind", "handoff", "--status", "retired",
        ]);
        assert_eq!(
            format_other_repos_hint(&[("beta".into(), 1)], &ns_filtered),
            Some("other repos: beta=1 -> sm list --all --kind handoff --status retired".into())
        );
    }

    fn sample_item(id: &str, title: &str, body: &str) -> Item {
        let mut it = Item::bare(id, "anvil", "fact", title, body, "decided");
        it.as_of = "2026-06-15T10:00:00+00:00".into();
        it
    }

    fn parse(argv: &[&str]) -> ArgMatches {
        let args: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
        let m = crate::cli::args::parse_args(&args, &mut CliOut::capture()).unwrap();
        m.subcommand_matches("list").unwrap().clone()
    }

    #[test]
    fn brief_and_text_format_status_markers_and_i64_max_offset_safely() {
        let active = sample_item("m_1", "Active title", "Active body");
        let mut sup = sample_item("m_2", "Old title", "Old body");
        sup.status = "superseded".into();
        sup.superseded_by = Some("m_1".into());
        let mut ret = sample_item("m_3", "Retired title", "Retired body");
        ret.status = "superseded".into();
        ret.tags = "retired:manual".into();
        ret.source = "task:T-1".into();
        ret.refs = "T-1 R-9".into();

        let page = ListPage {
            items: vec![active, sup, ret],
            total: 5,
            limit: 3,
            offset: 0,
            status: StatusFilter::All,
            repo: Some("anvil".into()),
            all_repos: false,
            scopes: vec![],
            other_repos: vec![],
        };
        let ns = parse(&[
            "list",
            "--repo",
            "my repo",
            "--source",
            " task: , agent:a b ",
            "--since",
            "2026-06-01 09:00:00",
            "--until",
            "2026-06-30",
            "--include-history",
            "--limit",
            "3",
        ]);
        let footer = footer_lines(&page, &ns);
        assert_eq!(
            footer,
            vec![
                "more: 2 remaining (showing 1-3 of 5) -> sm list --repo 'my repo' --source 'task:,agent:a b' --since '2026-06-01 09:00:00' --until 2026-06-30 --include-history --limit 3 --offset 3",
                "next: sm show m_1 m_2 m_3",
            ]
        );

        let brief = format_list_brief(&page, &footer);
        let lines: Vec<&str> = brief.lines().collect();
        assert_eq!(
            lines[0],
            "[m_1] #1 anvil fact decided 2026-06-15 ~6 tok: Active title"
        );
        assert_eq!(
            lines[1],
            "[m_2] #2 anvil fact decided 2026-06-15 ~5 tok [superseded_by=m_1]: Old title"
        );
        assert_eq!(
            lines[2],
            "[m_3] #3 anvil fact decided 2026-06-15 ~7 tok [retired: manual]: Retired title"
        );

        let text = format_list_text(&page, &[]);
        assert!(text.contains("as_of=2026-06-15 ~7 tok refs=R-9 retired: manual"));
        assert!(text.contains("superseded_by=m_1"));

        // i64::MAX offset does not overflow rank or footer comparisons.
        let huge = ListPage {
            items: vec![sample_item("m_max", "Edge", "Edge body")],
            total: i64::MAX,
            limit: 1,
            offset: i64::MAX,
            status: StatusFilter::Active,
            repo: None,
            all_repos: true,
            scopes: vec![],
            other_repos: vec![],
        };
        let ns_all = parse(&["list", "--all", "--offset", "99999999999999999999"]);
        assert_eq!(footer_lines(&huge, &ns_all), vec!["next: sm show m_max"]);
        assert!(format_list_brief(&huge, &[]).starts_with(&format!("[m_max] #{} ", 1u64 << 63)));
    }
}
