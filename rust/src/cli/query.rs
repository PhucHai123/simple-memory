//! The `query` command with its formatters, and the refs helpers that `related` and the hook
//! use too.

use std::collections::BTreeSet;

use clap::ArgMatches;

use crate::cli::CliOut;
use crate::cli::args::{CliInt, bool_arg, comma_arg, int_arg, str_arg, str_list_arg};
use crate::core::item::Item;
use crate::core::json::dumps_spaced;
use crate::core::rank::{BIAS_SCOPE_PREFIX, Why, clip, match_snippet};
use crate::core::tags::retired_label;
use crate::error::SmError;
use crate::service::query::{
    Lookup, QueryArgs, StrList, item_text, item_tokens, lookup_json, narrowing_flags, next_cmds,
    run_lookup, split_list,
};
use crate::service::recall::is_stopword;
use crate::service::usage::log_usage;
use crate::store::search::repo_names;

pub const MAX_TOTAL_CHARS: usize = 2400;
pub const CHARS_PER_HIT: usize = 600;
pub const MIN_TEXT_CHARS: usize = 80;
pub const HEADER_REFS_CHARS: usize = 100;
pub const HOOK_TITLE_CHARS: usize = 160;
pub const HOOK_REFS_CHARS: usize = 60;
pub const MAX_KNOWN_REPOS: usize = 5;

/// Leading refs that fit in max_chars (a longer first ref is
/// cut), then ` +N`.
pub fn compact_refs(refs: &str, max_chars: usize) -> String {
    let tokens: Vec<&str> = refs.split_whitespace().collect();
    let mut shown: Vec<String> = Vec::new();
    let mut used = 0;
    for tok in &tokens {
        let mut tok = (*tok).to_string();
        if shown.is_empty() && tok.chars().count() > max_chars {
            tok = format!(
                "{}...",
                super::take_chars(&tok, max_chars.saturating_sub(3))
            );
        }
        let cost = tok.chars().count() + usize::from(!shown.is_empty());
        if !shown.is_empty() && used + cost > max_chars {
            break;
        }
        shown.push(tok);
        used += cost;
    }
    let rest = tokens.len() - shown.len();
    let tail = if rest > 0 {
        format!(" +{rest}")
    } else {
        String::new()
    };
    format!("{}{tail}", shown.join(" "))
}

/// Status annotation for a superseded or retired item, shared by `query` and `list`.
pub(crate) fn status_marker(it: &crate::core::item::Item) -> Option<String> {
    match it.superseded_by.as_deref() {
        Some(by) if it.status == "superseded" && !by.is_empty() => {
            Some(format!("superseded_by={by}"))
        }
        _ if it.status == "superseded" => Some(format!("retired: {}", retired_label(&it.tags))),
        _ => None,
    }
}

/// Refs minus the one equal to the source after its `prefix:`.
pub fn refs_without_source(it: &crate::core::item::Item) -> String {
    let source_value = it.source.split_once(':').map_or("", |(_, v)| v);
    it.refs
        .split_whitespace()
        .filter(|t| *t != source_value)
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn why_text(why: &Why) -> String {
    let mut parts: Vec<String> = why.ref_hits.iter().map(|r| format!("ref:{r}")).collect();
    if why.phrase {
        parts.push("phrase".into());
    }
    if why.accent {
        parts.push("accent".into());
    }
    let n_terms = why.terms_matched.len() + why.terms_missing.len();
    if n_terms > 0 {
        parts.push(format!("terms:{}/{n_terms}", why.terms_matched.len()));
    }
    // kind, tag and date are in the header already, so only a scope bias says more
    parts.extend(
        why.bias
            .iter()
            .filter(|b| b.starts_with(BIAS_SCOPE_PREFIX))
            .map(|b| format!("bias:{b}")),
    );
    parts.join(",")
}

/// `shlex.quote(s)`: `[^\w@%+=:,./-]` with re.ASCII finds an unsafe char.
pub(crate) fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".into();
    }
    let safe = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    if s.chars().all(safe) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

pub fn shell_arg(text: &str) -> String {
    if text.chars().any(|c| "\"$`\\!".contains(c)) {
        shlex_quote(text)
    } else {
        format!("\"{text}\"")
    }
}

/// A query that starts with '-' goes after '--'.
pub fn query_cmd(text: &str, flags: &[String]) -> String {
    let mut parts = vec!["sm query".to_string()];
    if text.starts_with('-') {
        parts.extend(flags.iter().cloned());
        parts.push("--".into());
        parts.push(shell_arg(text));
    } else {
        parts.push(shell_arg(text));
        parts.extend(flags.iter().cloned());
    }
    parts.join(" ")
}

struct QueryOwned {
    tags: String,
    kinds: String,
    sources: String,
    scopes: String,
}

impl QueryOwned {
    fn from_matches(m: &ArgMatches) -> QueryOwned {
        QueryOwned {
            tags: comma_arg(m, "tag"),
            kinds: comma_arg(m, "kind"),
            sources: comma_arg(m, "source"),
            scopes: comma_arg(m, "in"),
        }
    }

    fn as_args<'a>(&'a self, m: &'a ArgMatches, bias: Option<&'a [String]>) -> QueryArgs<'a> {
        QueryArgs {
            limit: int_arg(m, "limit").value,
            tags: StrList::Str(&self.tags),
            kinds: StrList::Str(&self.kinds),
            sources: StrList::Str(&self.sources),
            since: str_arg(m, "since"),
            until: str_arg(m, "until"),
            bias: bias.map_or(StrList::None, StrList::List),
            all_repos: bool_arg(m, "all_repos"),
            repo: str_arg(m, "repo"),
            include_history: bool_arg(m, "include_history"),
            scopes: StrList::Str(&self.scopes),
            extra_scopes: StrList::None,
            home: None,
            cwd: None,
        }
    }
}

fn bias_of(m: &ArgMatches) -> Option<Vec<String>> {
    let raw = m
        .get_many::<String>("bias")
        .map(|xs| xs.map(String::as_str).collect::<Vec<_>>().join(","))?;
    if split_list(StrList::Str(&raw)).is_empty() {
        return None;
    }
    Some(crate::service::query::parse_bias(&raw).expect("validated by clap"))
}

/// (scope flags, filter flags) to carry into the footer commands; the filter flags start with
/// the `narrowing_flags`.
fn query_flags(m: &ArgMatches, owned: &QueryOwned) -> (Vec<String>, Vec<String>) {
    let s = |v: &str| v.to_string();
    let repo = str_arg(m, "repo");
    let paths = split_list(StrList::Str(&owned.scopes));
    let scope = if !paths.is_empty() {
        vec![s("--in"), paths.join(",")]
    } else if bool_arg(m, "all_repos") {
        vec![s("--all")]
    } else if !repo.is_empty() {
        vec![s("--repo"), shlex_quote(repo)]
    } else {
        vec![]
    };
    let mut filters = narrowing_flags(&owned.as_args(m, None));
    if bool_arg(m, "include_history") {
        filters.push(s("--include-history"));
    }
    if let Some(b) = bias_of(m).filter(|b| !b.is_empty()) {
        filters.extend([s("--bias"), b.join(",")]);
    }
    (scope, filters)
}

/// `str(limit)` and `str(limit + n)` for the --limit flag, which may lie past i64.
#[derive(Clone, Debug)]
struct LimitText(String);

impl LimitText {
    fn of(v: &CliInt) -> LimitText {
        LimitText(v.text.clone())
    }

    /// `limit + n` for a positive limit (a bad limit raised before any output) and n in 0..=10,
    /// by decimal digits, so it holds past i64.
    fn plus(&self, n: i64) -> String {
        let mut digits: Vec<u8> = self.0.bytes().map(|b| b - b'0').collect();
        let mut carry = n as u64;
        for d in digits.iter_mut().rev() {
            let sum = u64::from(*d) + carry;
            *d = (sum % 10) as u8;
            carry = sum / 10;
            if carry == 0 {
                break;
            }
        }
        let head = if carry > 0 {
            carry.to_string()
        } else {
            String::new()
        };
        head + &digits
            .iter()
            .map(|d| char::from(b'0' + d))
            .collect::<String>()
    }
}

fn footer_lines(lk: &Lookup, m: &ArgMatches, owned: &QueryOwned, limit: &LimitText) -> Vec<String> {
    let (scope, filters) = query_flags(m, owned);
    let with = |a: &[String], b: &[String]| -> Vec<String> { a.iter().chain(b).cloned().collect() };
    let narrow = narrowing_flags(&owned.as_args(m, None));
    let other_flags = with(&["--all".to_string()], &filters);
    // a missing term that is the whole query would repeat the more: line's other repos command
    let whole =
        (!lk.other_repos.is_empty()).then(|| crate::core::fold::fold(Some(lk.query.trim())));
    let mut lines = Vec::new();
    if !lk.missing.is_empty() {
        let parts: Vec<String> = lk
            .missing
            .iter()
            .map(|(term, n)| {
                // a stopword gets no suggested query
                let cmd = |flags: &[String]| {
                    if is_stopword(term) || (whole.as_ref() == Some(term) && flags == other_flags) {
                        String::new()
                    } else {
                        format!(" -> {}", query_cmd(term, flags))
                    }
                };
                if let Some(h) = lk.hidden.get(term) {
                    let rest = if h.filtered {
                        &filters[narrow.len()..]
                    } else {
                        &filters[..]
                    };
                    let mut flags = if h.other_repos {
                        with(&["--all".to_string()], rest)
                    } else {
                        with(&scope, rest)
                    };
                    if h.retired {
                        flags.push("--include-history".into());
                    }
                    format!("{term}: {} {}{}", h.n, h.by, cmd(&flags))
                } else if *n != 0 {
                    format!("{term}={n}{}", cmd(&with(&scope, &filters)))
                } else {
                    format!("{term}=0")
                }
            })
            .collect();
        lines.push(format!("missing: {}", parts.join("; ")));
    }
    let mut more = Vec::new();
    let full = lk.pool_cap.is_some_and(|c| c != 0);
    if lk.beyond_limit == 0 && full {
        // --limit took the whole pool: a wider limit shows no more, so the hint narrows the query
        more.push(format!(
            "matches may exist beyond the full pool of {} -> narrow the query: add a word, --kind, --tag or --since",
            lk.pool_cap.unwrap_or(0),
        ));
    }
    if lk.beyond_limit != 0 {
        let wider = limit.plus(lk.beyond_limit.min(10));
        let count = if full {
            format!("{}+", lk.beyond_limit)
        } else {
            lk.beyond_limit.to_string()
        };
        let pool = if full {
            format!(" (pool of {} full)", lk.pool_cap.unwrap_or(0))
        } else {
            String::new()
        };
        let flags = with(&with(&scope, &filters), &["--limit".to_string(), wider]);
        more.push(format!(
            "{count} beyond --limit {}{pool} -> {}",
            limit.0,
            query_cmd(&lk.query, &flags)
        ));
    }
    if !lk.other_repos.is_empty() {
        let plus = if lk.other_repos_cap.is_some_and(|c| c != 0) {
            "+"
        } else {
            ""
        };
        let counts = lk
            .other_repos
            .iter()
            .map(|(r, n)| format!("{r}={n}{plus}"))
            .collect::<Vec<_>>()
            .join(" ");
        more.push(format!(
            "other repos {counts} -> {}",
            query_cmd(&lk.query, &other_flags)
        ));
    }
    if !more.is_empty() {
        let line = format!("more: {}", more.join("; "));
        // no hit here: the other repos line comes first
        if lk.hits.is_empty() {
            lines.insert(0, line);
        } else {
            lines.push(line);
        }
    }
    if !lk.shared_refs.is_empty() {
        lines.push(format!(
            "refs: {}",
            lk.shared_refs
                .iter()
                .map(|(r, n)| format!("{r}={n}"))
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }
    // text offers `sm show` only: agents followed the `sm related` offer 1 time in 358; JSON
    // keeps both
    if let Some(show) = next_cmds(lk).first() {
        lines.push(format!("next: {show}"));
    }
    lines
}

/// One header line: id, rank, repo, kind, tag, as_of date and tokens, then `why` when given,
/// then refs and status.
pub fn item_header(it: &Item, rank: i128, why: Option<String>) -> String {
    let mut parts = vec![
        format!("[{}]", it.id),
        format!("#{rank}"),
        format!("repo={}", it.repo),
        format!("kind={}", it.kind),
        format!("tag={}", it.tag),
        format!("as_of={}", super::take_chars(&it.as_of, 10)),
        format!("~{} tok", item_tokens(it)),
    ];
    parts.extend(why);
    let refs = refs_without_source(it);
    if !refs.is_empty() {
        parts.push(format!("refs={}", compact_refs(&refs, HEADER_REFS_CHARS)));
    }
    if let Some(m) = status_marker(it) {
        parts.push(m);
    }
    parts.join(" ")
}

/// A cap per text so headers, texts and footer stay inside `budget` chars, each text keeping at
/// least min(len, MIN_TEXT_CHARS); short texts keep all, the long ones split the rest.
pub fn text_caps(
    headers: &[String],
    texts: &[String],
    footer: &[String],
    budget: usize,
) -> Vec<usize> {
    let budget = budget as i64;
    let lens: Vec<i64> = texts.iter().map(|t| t.chars().count() as i64).collect();
    let footer_chars: i64 = footer.iter().map(|l| l.chars().count() as i64 + 1).sum();
    let total_overhead: i64 = headers
        .iter()
        .map(|h| h.chars().count() as i64 + 4)
        .sum::<i64>()
        + footer_chars;
    let floor: i64 = lens.iter().map(|&n| n.min(MIN_TEXT_CHARS as i64)).sum();
    let avail_text = floor.max(budget - total_overhead);

    let mut caps = lens.clone();
    if caps.iter().sum::<i64>() > avail_text {
        let mut remaining = avail_text;
        let mut undecided: BTreeSet<usize> = (0..texts.len()).collect();
        while !undecided.is_empty() {
            let k = undecided.len() as i64;
            let share = remaining.div_euclid(k);
            let short: Vec<usize> = undecided
                .iter()
                .copied()
                .filter(|&i| lens[i] <= share)
                .collect();
            if short.is_empty() {
                let rem = remaining.rem_euclid(k);
                for (pos, &i) in undecided.iter().enumerate() {
                    let extra = i64::from((pos as i64) < rem);
                    caps[i] = (share + extra).max(0);
                }
                break;
            }
            for i in short {
                caps[i] = lens[i];
                remaining -= lens[i];
                undecided.remove(&i);
            }
        }
    }
    caps.into_iter().map(|c| c.max(0) as usize).collect()
}

/// One block per hit; hits and footer stay inside the larger of MAX_TOTAL_CHARS and CHARS_PER_HIT
/// per hit, each text keeping at least min(len, MIN_TEXT_CHARS).
pub fn format_query_text(lk: &Lookup, footer: &[String]) -> String {
    let headers: Vec<String> = lk
        .hits
        .iter()
        .enumerate()
        .map(|(i, s)| {
            item_header(
                &s.item,
                i as i128 + 1,
                Some(format!("why={}", why_text(&s.why))),
            )
        })
        .collect();
    let texts: Vec<String> = lk.hits.iter().map(|s| item_text(&s.item)).collect();
    let budget = MAX_TOTAL_CHARS.max(CHARS_PER_HIT * texts.len());
    let caps = text_caps(&headers, &texts, footer, budget);
    let mut blocks: Vec<String> = Vec::new();
    for (((s, header), text), &cap) in lk.hits.iter().zip(&headers).zip(&texts).zip(&caps) {
        let snippet = match_snippet(text, &s.why.terms_matched, &s.why.ref_hits, cap);
        blocks.push(format!("{header}\n  {snippet}"));
    }
    blocks.extend(footer.iter().cloned());
    blocks.join("\n")
}

/// One brief line: id, rank, repo, kind, tag, date, tokens and status, then the clipped title.
pub fn brief_line(it: &Item, rank: i128) -> String {
    let title = clip(
        &it.title.split_whitespace().collect::<Vec<_>>().join(" "),
        HOOK_TITLE_CHARS,
    );
    let marker = status_marker(it).map_or_else(String::new, |m| format!(" [{m}]"));
    format!(
        "[{}] #{rank} {} {} {} {} ~{} tok{marker}: {title}",
        it.id,
        it.repo,
        it.kind,
        it.tag,
        super::take_chars(&it.as_of, 10),
        item_tokens(it)
    )
}

pub fn format_query_brief(lk: &Lookup, footer: &[String]) -> String {
    let mut lines: Vec<String> = lk
        .hits
        .iter()
        .enumerate()
        .map(|(i, s)| brief_line(&s.item, i as i128 + 1))
        .collect();
    lines.extend(footer.iter().cloned());
    lines.join("\n")
}

fn print_query(
    lk: &Lookup,
    m: &ArgMatches,
    owned: &QueryOwned,
    limit: &LimitText,
    out: &mut CliOut,
) -> Result<(), SmError> {
    let format = str_arg(m, "format");
    if format == "json" {
        return out.print(&super::json_compact_spaced(&lookup_json(lk)));
    }
    let footer = footer_lines(lk, m, owned, limit);
    if lk.hits.is_empty() && footer.is_empty() {
        return Ok(());
    }
    let text = if format == "brief" {
        format_query_brief(lk, &footer)
    } else {
        format_query_text(lk, &footer)
    };
    out.print(&text)
}

fn join_query_tokens(parts: &[String]) -> String {
    if parts.len() <= 1 {
        return parts.first().cloned().unwrap_or_default();
    }
    parts
        .iter()
        .map(|tok| {
            if let Some(rest) = tok.strip_prefix('-')
                && rest.chars().any(char::is_whitespace)
                && !rest.contains('"')
            {
                format!("-\"{rest}\"")
            } else {
                tok.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn run(m: &ArgMatches, out: &mut CliOut) -> Result<i32, SmError> {
    let limit_text = LimitText::of(int_arg(m, "limit"));
    let owned = QueryOwned::from_matches(m);
    let bias = bias_of(m);
    let a = owned.as_args(m, bias.as_deref());
    let query = join_query_tokens(&str_list_arg(m, "query"));
    let repo = a.repo.trim();
    if a.all_repos && !repo.is_empty() {
        out.eprint(&format!(
            "--all searches every repo; --repo {repo} only gives that repo's items the current-repo boost"
        ))?;
    }
    let lookup = match run_lookup(&query, &a) {
        Err(e) if e.class == crate::config::UNKNOWN_SCOPE => {
            out.eprint(&e.msg)?;
            return Ok(2);
        }
        r => r?,
    };
    if !repo.is_empty() && !lookup.all_repos {
        let conn = crate::store::connect::connect(
            &crate::config::db_path_for(None)?.to_string_lossy(),
            None,
        )?;
        let mut names = repo_names(&conn)?;
        if !names.iter().any(|n| n == repo) {
            let typed = repo.to_lowercase();
            names.sort_by_key(|n| !n.to_lowercase().contains(&typed));
            let rest = names.len().saturating_sub(MAX_KNOWN_REPOS);
            names.truncate(MAX_KNOWN_REPOS);
            let more = if rest > 0 {
                format!(" (+{rest} more)")
            } else {
                String::new()
            };
            out.eprint(&format!(
                "no items in repo '{repo}'; known repos: {}{more}",
                names.join(", ")
            ))?;
        }
    }
    print_query(&lookup, m, &owned, &limit_text, out)?;
    let ids: Vec<String> = lookup.hits.iter().map(|h| h.item.id.clone()).collect();
    let text = |v: &str| dumps_spaced(&v.into());
    let flags = [
        (
            "bias",
            dumps_spaced(&lookup.bias.iter().map(String::as_str).collect()),
        ),
        ("kind", text(&owned.kinds)),
        ("tag", text(&owned.tags)),
        ("source", text(&owned.sources)),
        ("since", text(str_arg(m, "since"))),
        ("until", text(str_arg(m, "until"))),
        ("format", text(str_arg(m, "format"))),
        ("limit", limit_text.0.clone()),
        ("all", bool_arg(m, "all_repos").to_string()),
    ];
    log_usage("query", &ids, lookup.repo.as_deref(), &flags, None)?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::item::Item;
    use crate::core::rank::Scored;
    use indexmap::IndexMap;

    fn lookup(hits: Vec<Scored>) -> Lookup {
        Lookup {
            query: "q".into(),
            bias: vec![],
            repo: None,
            all_repos: false,
            scopes: vec![],
            limit: 4,
            hits,
            missing: vec![],
            beyond_limit: 0,
            pool_cap: None,
            other_repos: IndexMap::new(),
            other_repos_cap: None,
            shared_refs: vec![],
            hidden: IndexMap::new(),
        }
    }

    fn hit(id: &str, body: &str) -> Scored {
        let mut it = Item::bare(id, "r", "fact", "", body, "decided");
        it.as_of = "2026-01-01T00:00:00+00:00".into();
        Scored {
            item: it,
            why: Why {
                terms_matched: vec!["q".into()],
                ..Default::default()
            },
        }
    }

    #[test]
    fn compact_refs_cuts_and_counts() {
        assert_eq!(compact_refs("a b c", 3), "a b +1");
        assert_eq!(compact_refs("abcdefgh x", 6), "abc... +1");
        assert_eq!(compact_refs("", 6), "");
        assert_eq!(compact_refs("ab", 2), "ab");
    }

    #[test]
    fn refs_without_source_drops_the_source_value() {
        let mut it = Item::bare("m", "r", "task", "", "", "decided");
        it.refs = "T-1 x:y y".into();
        it.source = "tasklog:T-1".into();
        assert_eq!(refs_without_source(&it), "x:y y");
        it.source = "nocolon".into();
        assert_eq!(refs_without_source(&it), "T-1 x:y y");
    }

    #[test]
    fn why_text_parts() {
        let w = Why {
            ref_hits: vec!["A-1".into()],
            phrase: true,
            accent: true,
            terms_matched: vec!["a".into()],
            terms_missing: vec!["b".into()],
            bias: vec!["decided".into(), "scope:acme/globex".into()],
            score: 0.0,
        };
        assert_eq!(
            why_text(&w),
            "ref:A-1,phrase,accent,terms:1/2,bias:scope:acme/globex"
        );
        assert_eq!(why_text(&Why::default()), "");
    }

    #[test]
    fn shell_args_and_query_cmd() {
        assert_eq!(shell_arg("a b"), "\"a b\"");
        assert_eq!(shell_arg("it's $x"), "'it'\"'\"'s $x'");
        assert_eq!(shell_arg(""), "\"\"");
        assert_eq!(
            query_cmd("-R6", &["--all".into()]),
            "sm query --all -- \"-R6\""
        );
        assert_eq!(query_cmd("x", &["--all".into()]), "sm query \"x\" --all");
    }

    #[test]
    fn limit_text_adds_past_i64() {
        assert_eq!(
            LimitText("99999999999999999999999999999999999999999".into()).plus(10),
            "100000000000000000000000000000000000000009"
        );
        assert_eq!(
            LimitText::of(&CliInt::from_i64(i64::MAX)).plus(10),
            "9223372036854775817"
        );
        assert_eq!(LimitText::of(&CliInt::from_i64(4)).plus(3), "7");
        assert_eq!(LimitText::of(&CliInt::from_i64(95)).plus(10), "105");
        assert_eq!(LimitText::of(&CliInt::from_i64(1)).plus(0), "1");
    }

    #[test]
    fn text_budget_shares_the_space() {
        // two long texts and one short: the short keeps all, the long split the rest
        let lk = lookup(vec![
            hit("m_1", &"a".repeat(3000)),
            hit("m_2", "short"),
            hit("m_3", &"b".repeat(3000)),
        ]);
        let out = format_query_text(&lk, &[]);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 6);
        assert_eq!(lines[3], "  short");
        let headers: usize = [0, 2, 4]
            .iter()
            .map(|&i| lines[i].chars().count() + 4)
            .sum();
        // 2400 - headers - 5 left for the two long ones, split evenly (odd char to the first)
        let rest = 2400 - headers - 5;
        assert_eq!(lines[1].chars().count(), 2 + (rest - rest / 2) - 3 + 3);
        assert!(lines[1].ends_with("..."));
        assert_eq!(lines[5].chars().count(), 2 + rest / 2);
        // a superseded hit names its successor, else the retired label
        let mut gone = hit("m_4", "x");
        gone.item.status = "superseded".into();
        assert!(
            format_query_text(&lookup(vec![gone.clone()]), &[]).contains("retired: file deleted")
        );
        let mut manual = gone.clone();
        manual.item.tags = "retired:manual".into();
        assert!(format_query_text(&lookup(vec![manual]), &[]).contains("retired: manual"));
        gone.item.superseded_by = Some("m_5".into());
        assert!(format_query_text(&lookup(vec![gone]), &[]).contains("superseded_by=m_5"));
    }

    #[test]
    fn clip_keeps_short_text_and_cuts_on_chars() {
        assert_eq!(clip("abc", 5), "abc");
        // exactly at the cap: no "..."
        assert_eq!(clip("abcde", 5), "abcde");
        // 17 chars, cap 10: the first 7 chars, then "..."
        assert_eq!(clip("Tiếng Việt có dấu", 10), "Tiếng V...");
        // cap 9: the first 6 chars "Tiếng " lose the trailing space
        assert_eq!(clip("Tiếng Việt có dấu", 9), "Tiếng...");
    }

    #[test]
    fn brief_line_cuts_the_title() {
        let mut h = hit("m_1", "b");
        h.item.title = format!("{} {}", "t".repeat(170), "end");
        let mut sup = hit("m_2", "b");
        sup.item.title = "Old note".into();
        sup.item.status = "superseded".into();
        sup.item.superseded_by = Some("m_9".into());
        let mut ret = hit("m_3", "b");
        ret.item.title = "Retired note".into();
        ret.item.status = "superseded".into();
        ret.item.tags = "retired:manual".into();
        let line = format_query_brief(&lookup(vec![h, sup, ret]), &["next: x".into()]);
        assert_eq!(
            line,
            format!(
                "[m_1] #1 r fact decided 2026-01-01 ~44 tok: {}...\n\
                 [m_2] #2 r fact decided 2026-01-01 ~3 tok [superseded_by=m_9]: Old note\n\
                 [m_3] #3 r fact decided 2026-01-01 ~4 tok [retired: manual]: Retired note\n\
                 next: x",
                "t".repeat(157)
            )
        );
    }

    #[test]
    fn query_flags_normalizes_sources_and_quotes_shell_metacharacters() {
        let argv: Vec<String> = [
            "query",
            "kiwi",
            "--repo",
            "my repo's",
            "--source",
            " task: , , agent:a b;echo ",
            "--since",
            "2026-05-01 09:00:00",
            "--until",
            "2026-05-02",
        ]
        .map(String::from)
        .to_vec();
        let top = crate::cli::args::parse_args(&argv, &mut CliOut::capture()).unwrap();
        let m = top.subcommand_matches("query").unwrap();
        let owned = QueryOwned::from_matches(m);
        let (scope, filters) = query_flags(m, &owned);
        assert_eq!(scope, vec!["--repo", "'my repo'\"'\"'s'"]);
        assert_eq!(
            filters,
            vec![
                "--source",
                "'task:,agent:a b;echo'",
                "--since",
                "'2026-05-01 09:00:00'",
                "--until",
                "2026-05-02",
            ]
        );
        // Comma-only source is dropped from footer flags.
        let empty_src: Vec<String> = ["query", "kiwi", "--source", " , , "]
            .map(String::from)
            .to_vec();
        let top_empty = crate::cli::args::parse_args(&empty_src, &mut CliOut::capture()).unwrap();
        let m_empty = top_empty.subcommand_matches("query").unwrap();
        let owned_empty = QueryOwned::from_matches(m_empty);
        assert_eq!(query_flags(m_empty, &owned_empty), (vec![], vec![]));
    }
}
