//! The `stats` command and its text output.

use clap::ArgMatches;

use crate::cli::CliOut;
use crate::cli::args::{float_arg, str_arg};
use crate::error::SmError;
use crate::service::stats::{Stats, run_stats};

fn pct(part: i64, whole: i64) -> String {
    if whole == 0 {
        "n/a".into()
    } else {
        format!("{:.1}%", 100.0 * part as f64 / whole as f64)
    }
}

/// 6-significant-digit general format matching Python's `format(x, "g")`.
fn format_g(x: f64) -> String {
    const P: i32 = 6;
    if x.is_nan() {
        return "nan".into();
    }
    if x == f64::INFINITY {
        return "inf".into();
    }
    if x == f64::NEG_INFINITY {
        return "-inf".into();
    }
    let sign = if x.is_sign_negative() { "-" } else { "" };
    if x == 0.0 {
        return format!("{sign}0");
    }
    let spec = format!("{:.*e}", (P - 1) as usize, x.abs());
    let (mant, exp) = spec.split_once('e').expect("scientific format has e");
    let mut d: String = mant.chars().filter(|c| *c != '.').collect();
    while d.len() > 1 && d.ends_with('0') {
        d.pop();
    }
    let decpt: i32 = exp.parse::<i32>().expect("exponent is int") + 1;
    let body = if decpt <= -4 || decpt > P {
        let e = decpt - 1;
        let mut s = d[..1].to_string();
        if d.len() > 1 {
            s.push('.');
            s.push_str(&d[1..]);
        }
        let esign = if e < 0 { '-' } else { '+' };
        format!("{s}e{esign}{:02}", e.abs())
    } else if decpt <= 0 {
        format!("0.{}{d}", "0".repeat((-decpt) as usize))
    } else if decpt as usize >= d.len() {
        format!("{d}{}", "0".repeat(decpt as usize - d.len()))
    } else {
        format!("{}.{}", &d[..decpt as usize], &d[decpt as usize..])
    };
    format!("{sign}{body}")
}

/// Float display with at least one decimal place (e.g. `0.0`, `1.5`), matching Python `repr(f)`.
fn format_age_hours(a: f64) -> String {
    let s = a.to_string();
    if s.contains('.') || s.contains('e') || s.contains('E') {
        s
    } else {
        format!("{s}.0")
    }
}

fn kv<K: std::fmt::Display>(m: impl IntoIterator<Item = (K, i64)>) -> String {
    m.into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn print_stats(st: &Stats, out: &mut CliOut) -> Result<(), SmError> {
    let store = &st.store;
    let breakdown = store.status_breakdown();
    let status = kv(breakdown.iter().map(|(k, v)| (k, *v)));
    let total: i64 = breakdown.values().sum();
    let line = format!("store: items={total} {status}");
    out.print(line.trim_end_matches(char::is_whitespace))?;
    let active = store.active;
    out.print(&format!(
        "  repos (active, top {} of {}): {}",
        store.repos.len(),
        store.repo_count,
        kv(store.repos.iter().map(|(k, v)| (k, *v)))
    ))?;
    out.print(&format!(
        "  kinds (active): {}",
        kv(store.kinds.iter().map(|(k, v)| (k, *v)))
    ))?;
    out.print(&format!(
        "  tags (active): {}",
        kv(store.tags.iter().map(|(k, v)| (k, *v)))
    ))?;
    out.print(&format!(
        "  unassigned={} ({}) legacy={} ({}) of active",
        store.unassigned,
        pct(store.unassigned, active),
        store.legacy,
        pct(store.legacy, active)
    ))?;
    let by_repo = kv(st.stale_repos.iter().map(|(k, v)| (k, *v)));
    let tags = crate::service::upkeep::STALE_TAGS.join(" or ");
    out.print(&format!(
        "  stale ({tags}, older than {} days): {}{}",
        crate::service::upkeep::STALE_DAYS,
        st.stale_total,
        if by_repo.is_empty() {
            String::new()
        } else {
            format!(" ({by_repo})")
        }
    ))?;
    if let Some((paths, outside)) = &st.scopes {
        out.print("scopes:")?;
        for (p, n) in paths {
            let indent = "  ".repeat(p.matches('/').count() + 1);
            out.print(&format!("{indent}{p} active={n}"))?;
        }
        out.print(&format!("  outside: active={outside}"))?;
    }
    let rec = &st.recall;
    let days = format_g(st.days);
    out.print(&format!(
        "recall (last {days} days, since {}): hook_runs={} with_injection={} injections={} injected_ids={}",
        st.since, rec.hook_runs, rec.with_injection, rec.injections, rec.injected_ids
    ))?;
    if !rec.failed_runs.is_empty() {
        let n: i64 = rec.failed_runs.values().sum();
        out.print(&format!(
            "  failed runs (nothing injected): {n} ({})",
            kv(rec.failed_runs.iter().map(|(k, v)| (k, *v)))
        ))?;
    }
    if !rec.fallback_runs.is_empty() {
        let n: i64 = rec.fallback_runs.values().sum();
        out.print(&format!(
            "  fallback runs (local keywords): {n} ({})",
            kv(rec.fallback_runs.iter().map(|(k, v)| (k, *v)))
        ))?;
        let paths: Vec<String> = rec
            .by_path
            .iter()
            .map(|(p, b)| {
                format!(
                    "{p} with_injection={} opened={} of {} ({})",
                    b.with_injection,
                    b.opened_ids,
                    b.tracked_ids,
                    pct(b.opened_ids, b.tracked_ids)
                )
            })
            .collect();
        out.print(&format!("  by path: {}", paths.join("; ")))?;
    }
    match &rec.tracked_since {
        None => out.print("  opened: no usage.log rows yet")?,
        Some(ts) => out.print(&format!(
            "  opened with sm show: {} of {} ids injected since usage.log began {ts} ({}); usage_rows={}",
            rec.opened_ids,
            rec.tracked_ids,
            pct(rec.opened_ids, rec.tracked_ids),
            rec.usage_rows
        ))?,
    }
    let bad: Vec<String> = [
        ("hook.log", rec.bad_rows.0),
        (crate::service::usage::USAGE_LOG, rec.bad_rows.1),
    ]
    .iter()
    .filter(|(_, v)| *v != 0)
    .map(|(k, v)| format!("{k}={v}"))
    .collect();
    if !bad.is_empty() {
        out.print(&format!("  unreadable rows: {}", bad.join(" ")))?;
    }
    out.print(&format!(
        "never opened, injected 5+ times since usage.log began: {}",
        st.never_opened.len()
    ))?;
    let none = |x: &Option<String>| x.clone().unwrap_or_else(|| "None".into());
    for (id, n, repo, kind, status) in &st.never_opened {
        out.print(&format!(
            "  [{id}] injections={n} repo={} kind={} status={status}",
            none(repo),
            none(kind)
        ))?;
    }
    let cu = &st.catch_up;
    let last = match &cu.last {
        Some((ts, ok)) => format!("{ts} {}", if *ok { "ok" } else { "failed" }),
        None => "none".into(),
    };
    out.print(&format!(
        "catch-up (last {days} days): runs={} failed={} last={last}",
        cu.runs, cu.failed
    ))?;
    if !cu.part_failures.is_empty() {
        out.print(&format!(
            "  part failures: {}",
            kv(cu.part_failures.iter().map(|(k, v)| (k, *v)))
        ))?;
    }
    if cu.bad_rows != 0 {
        out.print(&format!("  unreadable rows: catchup.log={}", cu.bad_rows))?;
    }
    let age = match st.backups.1 {
        None => "none".into(),
        Some(a) => format!("{}h", format_age_hours(a)),
    };
    out.print(&format!("backups: count={} newest_age={age}", st.backups.0))
}

pub fn run(m: &ArgMatches, out: &mut CliOut) -> Result<i32, SmError> {
    let st = run_stats(float_arg(m, "days"), None, None)?;
    if str_arg(m, "format") == "json" {
        out.print(&super::json_compact_spaced(&super::py_to_json(
            &st.value(),
        )?))?;
    } else {
        print_stats(&st, out)?;
    }
    Ok(0)
}
