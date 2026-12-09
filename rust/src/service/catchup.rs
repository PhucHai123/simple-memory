//! `sm import catch-up`: the imports, retirements, backup and prune that no agent remembers to
//! run. Each part raises on failure; one failure never stops the next part, except a failed
//! backup, which skips every part that writes memory.db. Each run appends one F2 row to
//! `<home>/catchup.log`.

use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Instant;

use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::config::{aliases_val, db_path_for, home_dir_for, load_config_value};
use crate::core::json::dumps_spaced;
use crate::core::path::{ensure_dir, file_name_str, glob_pattern, path_mtime, read_text_strict};
use crate::core::text::{char_slice, check_utf8, splitlines};
use crate::error::SmError;
use crate::py::path::PyPath;
use crate::service::backup::{backup_age_hours, run_backup_keep};
use crate::service::capture::{Run, run_process};
use crate::service::doctor::{
    find_repo_dir, import_lag, import_lag_by_repo, is_missing_entry, tasklog_repo_dirs,
};
use crate::service::import_::{
    cfg_on_val, cfg2_val, float_of_val, int_of_val, run_automemory_import, run_import,
};
use crate::store::connect::connect;
use crate::store::items::retire_item;

pub const PRUNE_DAYS: f64 = 14.0;
pub const LOG_MAX_BYTES: u64 = 1_000_000;
pub const LOG_KEEP_ROWS: usize = 500;

pub type Counts = IndexMap<&'static str, i64>;

fn counts(pairs: &[(&'static str, i64)]) -> Counts {
    pairs.iter().copied().collect()
}

fn automemory(home: &Path, cfg: &toml::Value, dry_run: bool) -> Result<Counts, SmError> {
    if !cfg_on_val(cfg, "automemory", "enabled")? {
        return Ok(counts(&[("skipped", 1)]));
    }
    let h = home.to_string_lossy();
    let r = run_automemory_import(None, dry_run, Some(&h))?;
    Ok(counts(&[
        ("added", r.added),
        ("updated", r.updated),
        ("retired", r.retired),
        ("unchanged", r.unchanged),
        ("unreadable", r.unreadable.len() as i64),
        ("unmapped", r.unmapped.len() as i64),
    ]))
}

/// `_imports`: import each task log and handoff that `sm doctor --imports` lists as `not_stored:`
/// (a task log whose body changed since its import is one); each task log it lists as
/// `unreadable:` counts as a failed row.
fn imports(home: &Path, cfg: &toml::Value, dry_run: bool) -> Result<Counts, SmError> {
    let h = home.to_string_lossy();
    let conn = connect(&db_path_for(Some(&h))?.to_string_lossy(), None)?;
    let lag = import_lag(&conn, cfg, Some(&h))?;
    drop(conn);
    let mut c = counts(&[
        ("not_stored", lag.not_stored.len() as i64),
        ("inserted", 0),
        ("failed_rows", lag.unreadable.len() as i64),
    ]);
    for path in &lag.not_stored {
        let kind = if path.ends_with(".yaml") {
            "tasklog"
        } else {
            "handoff"
        };
        let res = run_import(kind, path, dry_run, false, Some(&h))?;
        c["inserted"] += res.inserted;
        c["failed_rows"] += res.failed_rows.len() as i64;
    }
    Ok(c)
}

fn git(repo_dir: &Path, args: &[&str]) -> Vec<String> {
    let mut argv = vec![
        "git".to_string(),
        "-C".to_string(),
        repo_dir.to_string_lossy().into_owned(),
    ];
    argv.extend(args.iter().map(|a| a.to_string()));
    argv
}

fn in_git_repo(repo_dir: &Path) -> Result<bool, SmError> {
    let has_git_marker = repo_dir.join(".git").symlink_metadata().is_ok();
    let r = Run {
        argv: git(repo_dir, &["rev-parse", "--git-dir"]),
        timeout: Some(10.0),
        text: true,
        ..Default::default()
    };
    let res = run_process(&r)?;
    if res.returncode == 0 {
        return Ok(true);
    }
    if !has_git_marker
        && res
            .stderr
            .to_ascii_lowercase()
            .contains("not a git repository")
    {
        return Ok(false);
    }
    let err = res.stderr.trim();
    Err(SmError::runtime(if err.is_empty() {
        format!(
            "git rev-parse failed in {} with code {}",
            repo_dir.display(),
            res.returncode
        )
    } else {
        format!("git rev-parse failed in {}: {err}", repo_dir.display())
    }))
}

/// The checkouts of the repo; none for a folder outside git.
fn worktrees(repo_dir: &Path) -> Result<Vec<PathBuf>, SmError> {
    if !in_git_repo(repo_dir)? {
        return Ok(Vec::new());
    }
    let r = Run {
        argv: git(repo_dir, &["worktree", "list", "--porcelain"]),
        timeout: Some(10.0),
        text: true,
        check: true,
        ..Default::default()
    };
    let out = run_process(&r)?.stdout;
    Ok(splitlines(&out, false)
        .into_iter()
        .filter_map(|l| l.strip_prefix("worktree ").map(PathBuf::from))
        .collect())
}

/// The branch tips of the repo; none for a folder outside git.
fn branch_refs(repo_dir: &Path) -> Result<Vec<String>, SmError> {
    if !in_git_repo(repo_dir)? {
        return Ok(Vec::new());
    }
    let r = Run {
        argv: git(
            repo_dir,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/heads",
                "refs/remotes",
            ],
        ),
        timeout: Some(10.0),
        text: true,
        check: true,
        ..Default::default()
    };
    Ok(run_process(&r)?
        .stdout
        .split_whitespace()
        .map(String::from)
        .collect())
}

/// One `git cat-file --batch-check` over all refs.
fn at_a_branch_tip(repo_dir: &Path, refs: &[String], rel_path: &str) -> Result<bool, SmError> {
    if refs.is_empty() {
        return Ok(false);
    }
    let input: String = refs.iter().map(|r| format!("{r}:./{rel_path}\n")).collect();
    let r = Run {
        argv: git(repo_dir, &["cat-file", "--batch-check"]),
        input: Some(input),
        timeout: Some(10.0),
        text: true,
        check: true,
        ..Default::default()
    };
    let out = run_process(&r)?.stdout;
    Ok(splitlines(&out, false)
        .into_iter()
        .any(|l| l.split_whitespace().nth(1) == Some("blob")))
}

static TASK_ID_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d{4})(\d{2})(\d{2})-([^\n]+)\n?\z").expect("task id regex"));

/// `_TASK_ID_RE.match(s)` for `^(\d{4})(\d{2})(\d{2})-(.+)$`: the date digits and the name.
pub fn task_id_match(s: &str) -> Option<(String, String, String, String)> {
    let caps = TASK_ID_PREFIX_RE.captures(s)?;
    Some((
        caps[1].to_string(),
        caps[2].to_string(),
        caps[3].to_string(),
        caps[4].to_string(),
    ))
}

/// `_retire_missing`: retire each active task item whose file is gone from every checkout and
/// branch of its repo.
fn retire_missing(home: &Path, cfg: &toml::Value, dry_run: bool) -> Result<Counts, SmError> {
    let h = home.to_string_lossy();
    let tl_roots = cfg2_val(cfg, "upkeep", "tasklog_roots")?;
    let al = aliases_val(cfg);
    let mut repo_dirs: IndexMap<String, Option<PathBuf>> =
        tasklog_repo_dirs(tl_roots, &al, Some(&h))?
            .into_iter()
            .map(|(k, v)| (k, Some(v)))
            .collect();
    let mut wts: IndexMap<String, Vec<PathBuf>> = IndexMap::new();
    let mut refs: IndexMap<String, Vec<String>> = IndexMap::new();
    let mut c = counts(&[
        ("candidates", 0),
        ("retired", 0),
        ("in_worktree", 0),
        ("on_branch", 0),
        ("no_folder", 0),
    ]);
    let conn = connect(&db_path_for(Some(&h))?.to_string_lossy(), None)?;
    let (_, missing) = import_lag_by_repo(&conn, cfg, Some(&h))?;
    for (repo, source) in &missing {
        let dir = if let Some(cached) = repo_dirs.get(repo) {
            cached.clone()
        } else {
            let found = find_repo_dir(tl_roots, &al, Some(&h), repo)?;
            repo_dirs.insert(repo.clone(), found.clone());
            found
        };
        let mut stmt = conn
            .prepare("SELECT id FROM items WHERE repo = ? AND source = ? AND status = 'active'")?;
        let ids = stmt
            .query_map([repo, source], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in ids {
            c["candidates"] += 1;
            let Some(dir) = dir.clone() else {
                c["no_folder"] += 1;
                continue;
            };
            if !wts.contains_key(repo) {
                wts.insert(repo.clone(), worktrees(&dir)?);
                refs.insert(repo.clone(), branch_refs(&dir)?);
            }
            if let Some((y, m, d, rest)) =
                task_id_match(source.strip_prefix("task:").unwrap_or(source))
            {
                let name = format!("{rest}.yaml");
                let mut found = false;
                for wt in &wts[repo] {
                    if !glob_pattern(&wt.join("docs/tasklog"), &format!("*/{name}"))?.is_empty() {
                        found = true;
                        break;
                    }
                }
                if found {
                    c["in_worktree"] += 1;
                    continue;
                }
                let rel = format!("docs/tasklog/{y}-{m}-{d}/{name}");
                if at_a_branch_tip(&dir, &refs[repo], &rel)? {
                    c["on_branch"] += 1;
                    continue;
                }
            }
            // a dry run counts the item as the other parts count theirs: what the run would do
            c["retired"] += if dry_run { 1 } else { retire_item(&conn, &id)? };
        }
    }
    Ok(c)
}

fn backup(home: &Path, cfg: &toml::Value, dry_run: bool) -> Result<Counts, SmError> {
    let h = home.to_string_lossy();
    if !db_path_for(Some(&h))?.is_file() {
        return Ok(counts(&[("made", 0), ("deleted", 0)]));
    }
    let age = backup_age_hours(Some(&h))?;
    if let Some(a) = age
        && a < float_of_val(cfg2_val(cfg, "backup", "interval_hours")?)?
    {
        return Ok(counts(&[("made", 0), ("deleted", 0)]));
    }
    if dry_run {
        return Ok(counts(&[("made", 1), ("deleted", 0)]));
    }
    let keep = int_of_val(cfg2_val(cfg, "backup", "keep")?)?;
    if keep < 1 {
        return Err(SmError::value(format!(
            "--keep must be at least 1, got {keep}"
        )));
    }
    let res = run_backup_keep(Some(usize::try_from(keep).unwrap_or(usize::MAX)), Some(&h))?;
    Ok(counts(&[
        ("made", 1),
        ("deleted", res.deleted.len() as i64),
        ("items", res.items),
    ]))
}

fn sessions(home: &Path, cfg: &toml::Value, dry_run: bool) -> Result<Counts, SmError> {
    if !cfg_on_val(cfg, "capture", "enabled")? {
        return Ok(counts(&[("skipped", 1)]));
    }
    crate::service::capture::run(home, cfg, dry_run)
}

fn upkeep(home: &Path, _cfg: &toml::Value, dry_run: bool) -> Result<Counts, SmError> {
    let r = crate::service::upkeep::run(home, dry_run)?;
    Ok(counts(&[
        ("sessions", r.sessions),
        ("superseded", r.superseded),
        ("handoffs_without_session", r.handoffs_without_session),
    ]))
}

/// `_prune`: delete prompt-hook state files (`claude-*.json`, `agy-*`) not written for 14 days.
fn prune(home: &Path, _cfg: &toml::Value, dry_run: bool) -> Result<Counts, SmError> {
    let hook_dir = home.join("hook");
    if !hook_dir.is_dir() {
        return Ok(counts(&[("deleted", 0)]));
    }
    let cutoff = crate::clock::now_epoch() - PRUNE_DAYS * 86400.0;
    let mut deleted = 0;
    for pattern in ["claude-*.json", "agy-*"] {
        for f in glob_pattern(&hook_dir, pattern)? {
            if f.is_file() && path_mtime(&f)? < cutoff {
                if !dry_run {
                    std::fs::remove_file(&f).map_err(|e| SmError::from_io(&e, Some(&f)))?;
                }
                deleted += 1;
            }
        }
    }
    Ok(counts(&[("deleted", deleted)]))
}

type Part = fn(&Path, &toml::Value, bool) -> Result<Counts, SmError>;

/// F1 registry. The backup runs first, so a part that writes has a copy from before it.
pub const PARTS: [(&str, Part); 7] = [
    ("backup", backup),
    ("automemory", automemory),
    ("imports", imports),
    ("retire_missing", retire_missing),
    ("upkeep", upkeep),
    ("sessions", sessions),
    ("prune", prune),
];
/// Parts that write memory.db: skipped when the backup fails, so no write runs without a copy.
pub const WRITES_DB: [&str; 5] = [
    "automemory",
    "imports",
    "retire_missing",
    "upkeep",
    "sessions",
];
pub const SKIPPED_NO_BACKUP: &str = "skipped: backup failed";

pub const LOCK_HELD_MESSAGE: &str =
    "error: a catch-up holds hook/catchup.lock; run this again when it ends";

/// Native `catchup_lock`: non-blocking flock on `hook/catchup.lock`.
pub fn catchup_lock_path(home: &Path) -> Result<Option<std::fs::File>, SmError> {
    let hook = home.join("hook");
    ensure_dir(&hook)?;
    let path = hook.join("catchup.lock");
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o644)
        .open(&path)
        .map_err(|e| SmError::from_io(&e, Some(&path)))?;
    // SAFETY: flock on a descriptor this File owns; the lock goes when the File closes.
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(Some(f));
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
        return Ok(None);
    }
    Err(SmError::from_io(&err, None))
}

/// Stream C boundary wrapper taking `&PyPath` (called by `cli/upkeep.rs`).
pub fn catchup_lock(home: &PyPath) -> Result<Option<std::fs::File>, SmError> {
    catchup_lock_path(&home.to_os())
}

/// One part's row in the F2 log row.
#[derive(Clone, Debug, PartialEq)]
pub struct PartRow {
    pub ok: bool,
    pub ms: i64,
    pub counts: Counts,
    pub error: Option<String>,
}

/// The F2 row a run appends to catchup.log.
#[derive(Clone, Debug, PartialEq)]
pub struct CatchupRow {
    pub ts: String,
    pub ok: bool,
    pub ms: i64,
    pub parts: IndexMap<&'static str, PartRow>,
}

impl CatchupRow {
    /// Native `serde_json::Value` form of the F2 log row.
    pub fn json_value(&self) -> Value {
        let mut parts = Map::new();
        for (name, p) in &self.parts {
            let mut c = Map::new();
            for (k, v) in &p.counts {
                c.insert((*k).to_string(), json!(*v));
            }
            parts.insert(
                (*name).to_string(),
                json!({
                    "ok": p.ok,
                    "ms": p.ms,
                    "counts": Value::Object(c),
                    "error": p.error,
                }),
            );
        }
        json!({
            "ts": self.ts,
            "ok": self.ok,
            "ms": self.ms,
            "parts": Value::Object(parts),
        })
    }
}

fn ms_since(t: Instant) -> i64 {
    t.elapsed().as_millis() as i64
}

/// `run_catchup(home=...)`: every part under a non-blocking lock; None when another catch-up
/// holds it.
pub fn run_catchup(home: Option<&str>) -> Result<Option<CatchupRow>, SmError> {
    let h = home_dir_for(home)?;
    let Some(_lock) = catchup_lock_path(&h)? else {
        return Ok(None);
    };
    let h_str = h.to_string_lossy().into_owned();
    let cfg = load_config_value(Some(&h_str))?;
    let started = Instant::now();
    let mut row = CatchupRow {
        ts: crate::clock::now_utc()
            .format("%Y-%m-%dT%H:%M:%S+00:00")
            .to_string(),
        ok: true,
        ms: 0,
        parts: IndexMap::new(),
    };
    for (name, part) in PARTS {
        let t0 = Instant::now();
        let (counts, error) = if WRITES_DB.contains(&name) && !row.parts["backup"].ok {
            (Counts::new(), Some(SKIPPED_NO_BACKUP.to_string()))
        } else {
            match part(&h, &cfg, false) {
                Ok(c) => (c, None),
                Err(e) => {
                    row.ok = false;
                    let msg = e.msg.split_whitespace().collect::<Vec<_>>().join(" ");
                    let shown = if is_missing_entry(&e) {
                        msg
                    } else {
                        format!("{}: {}", e.python_name(), char_slice(&msg, None, Some(300)))
                    };
                    (Counts::new(), Some(shown))
                }
            }
        };
        row.parts.insert(
            name,
            PartRow {
                ok: error.is_none(),
                ms: ms_since(t0),
                counts,
                error,
            },
        );
    }
    row.ms = ms_since(started);
    let log = h.join("catchup.log");
    let line = dumps_spaced(&row.json_value()) + "\n";
    {
        use std::io::Write;
        let mut fh = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&log)
            .map_err(|e| SmError::from_io(&e, Some(&log)))?;
        check_utf8(&line)?;
        fh.write_all(line.as_bytes())
            .map_err(|e| SmError::from_io(&e, None))?;
    }
    let size = std::fs::metadata(&log)
        .map_err(|e| SmError::from_io(&e, Some(&log)))?
        .len();
    if size > LOG_MAX_BYTES {
        keep_newest_rows(&log, LOG_KEEP_ROWS)?;
    }
    Ok(Some(row))
}

/// Rewrite the log with its newest rows through a temp file.
pub fn keep_newest_rows(log: &Path, keep: usize) -> Result<(), SmError> {
    let text = read_text_strict(log)?;
    let rows = splitlines(&text, true);
    let rows = &rows[rows.len().saturating_sub(keep)..];
    let tmp = log.with_file_name(format!("{}.tmp", file_name_str(log)));
    let body = rows.concat();
    check_utf8(&body)?;
    std::fs::write(&tmp, body.as_bytes()).map_err(|e| SmError::from_io(&e, Some(&tmp)))?;
    std::fs::rename(&tmp, log)
        .map_err(|e| SmError::os(e.raw_os_error().unwrap_or(0), Some(&tmp), Some(log)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_id_match_follows_the_pattern() {
        let m = |s: &str| task_id_match(s);
        assert_eq!(
            m("20260102-fix-x"),
            Some(("2026".into(), "01".into(), "02".into(), "fix-x".into()))
        );
        assert_eq!(
            m("2026010٣-a\n"),
            Some(("2026".into(), "01".into(), "0٣".into(), "a".into()))
        );
        assert_eq!(m("20260102-"), None);
        assert_eq!(m("20260102-a\nb"), None);
        assert_eq!(m("2026-01-02-a"), None);
        // Each value below is what Python 3.14 `_TASK_ID_RE.match` gives.
        assert_eq!(m("20260102-a\n\n"), None);
        assert_eq!(m("202601021-x"), None);
        assert_eq!(m("20260102_x"), None);
        assert_eq!(m(""), None);
    }

    #[test]
    fn keep_newest_rows_keeps_the_tail() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("catchup.log");
        std::fs::write(&log, "a\nb\r\nc\n").unwrap();
        keep_newest_rows(&log, 2).unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "b\nc\n");
        keep_newest_rows(&log, 5).unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "b\nc\n");
    }

    #[test]
    fn the_lock_is_exclusive_until_released_and_its_file_mode_is_0644() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("sm");
        let held = catchup_lock_path(&home).unwrap();
        assert!(held.is_some());
        let mode = std::fs::metadata(home.join("hook/catchup.lock"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode & 0o133, 0, "mode {mode:o} is 0o644 under a umask");
        assert!(catchup_lock_path(&home).unwrap().is_none());
        drop(held);
        let again = (0..100).find_map(|_| {
            let l = catchup_lock_path(&home).unwrap();
            if l.is_none() {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            l
        });
        assert!(again.is_some());
    }

    #[test]
    fn prune_deletes_hook_state_older_than_fourteen_days_only() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let hook = home.join("hook");
        std::fs::create_dir_all(&hook).unwrap();
        let now = std::time::SystemTime::now();
        let day = std::time::Duration::from_secs(86_400);
        for (name, age) in [
            ("claude-new.json", day * 13),
            ("claude-old.json", day * 15),
            ("agy-old", day * 15),
            ("other-old.json", day * 15),
        ] {
            let f = std::fs::File::create(hook.join(name)).unwrap();
            f.set_modified(now - age).unwrap();
        }
        let empty = toml::Value::Table(toml::Table::new());
        assert_eq!(prune(home, &empty, true).unwrap()["deleted"], 2);
        assert_eq!(std::fs::read_dir(&hook).unwrap().count(), 4);
        assert_eq!(prune(home, &empty, false).unwrap()["deleted"], 2);
        let mut left: Vec<String> = std::fs::read_dir(&hook)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["claude-new.json", "other-old.json"]);
    }

    #[test]
    fn a_failed_backup_skips_every_part_that_writes_the_store() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("memory.db"), "not a database").unwrap();
        let row = run_catchup(dir.path().to_str()).unwrap().unwrap();
        assert!(!row.parts["backup"].ok);
        for (name, _) in PARTS {
            let skipped = row.parts[name].error.as_deref() == Some(SKIPPED_NO_BACKUP);
            assert_eq!(skipped, WRITES_DB.contains(&name), "{name}");
        }
    }

    #[test]
    fn a_held_lock_skips_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let _held = catchup_lock_path(dir.path()).unwrap();
        assert_eq!(run_catchup(dir.path().to_str()).unwrap(), None);
        assert!(!dir.path().join("catchup.log").exists());
    }

    #[test]
    fn retire_missing_dry_run_counts_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = std::fs::canonicalize(dir.path()).unwrap();
        let gh = tmp.join("gh");
        let repo = gh.join("r1");
        std::fs::create_dir_all(repo.join("docs/tasklog/2026-11-01")).unwrap();
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(&repo)
            .env("HOME", &tmp)
            .output()
            .unwrap();
        assert!(init.status.success());
        let home = tmp.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[upkeep]\ntasklog_roots = [\"{}\"]\nhandoff_dirs = []\n",
                gh.display()
            ),
        )
        .unwrap();
        let t = repo.join("docs/tasklog/2026-11-01/090000-baba-y.yaml");
        let id = "20261101-090000-baba-y";
        std::fs::write(&t, format!("id: {id}\ntitle: T {id}\nas_of: 2026-11-01T09:00:00+00:00\nresults:\n  - done {id}\n")).unwrap();
        let h = home.to_str().unwrap();
        run_import("tasklog", t.to_str().unwrap(), false, false, Some(h)).unwrap();
        std::fs::remove_file(&t).unwrap();
        let task_rows = || -> Vec<(String, Option<String>)> {
            let conn = connect(&home.join("memory.db").to_string_lossy(), None).unwrap();
            let mut stmt = conn
                .prepare(
                    "SELECT status, superseded_by FROM items WHERE kind = 'task' ORDER BY rowid",
                )
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        let cfg = load_config_value(Some(h)).unwrap();
        let want = |retired| {
            counts(&[
                ("candidates", 1),
                ("retired", retired),
                ("in_worktree", 0),
                ("on_branch", 0),
                ("no_folder", 0),
            ])
        };
        assert_eq!(retire_missing(&home, &cfg, true).unwrap(), want(1));
        assert_eq!(task_rows(), vec![("active".to_string(), None)]);
        assert_eq!(retire_missing(&home, &cfg, false).unwrap()["retired"], 1);
        assert_eq!(task_rows(), vec![("superseded".to_string(), None)]);
    }

    #[test]
    fn retire_missing_retires_when_docs_tasklog_folder_was_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = std::fs::canonicalize(dir.path()).unwrap();
        let gh = tmp.join("gh");
        let repo = gh.join("r1");
        let tl_dir = repo.join("docs/tasklog/2026-11-01");
        std::fs::create_dir_all(&tl_dir).unwrap();
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(&repo)
            .env("HOME", &tmp)
            .output()
            .unwrap();
        assert!(init.status.success());
        let home = tmp.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[upkeep]\ntasklog_roots = [\"{}\"]\nhandoff_dirs = []\n",
                gh.display()
            ),
        )
        .unwrap();
        let t = tl_dir.join("090000-baba-y.yaml");
        let id = "20261101-090000-baba-y";
        std::fs::write(
            &t,
            format!(
                "id: {id}\ntitle: T {id}\nas_of: 2026-11-01T09:00:00+00:00\nresults:\n  - done\n"
            ),
        )
        .unwrap();
        let h = home.to_str().unwrap();
        run_import("tasklog", t.to_str().unwrap(), false, false, Some(h)).unwrap();
        std::fs::remove_dir_all(repo.join("docs/tasklog")).unwrap();
        let cfg = load_config_value(Some(h)).unwrap();
        let c = retire_missing(&home, &cfg, false).unwrap();
        assert_eq!((c["candidates"], c["retired"], c["no_folder"]), (1, 1, 0));
    }

    #[test]
    fn retire_missing_keeps_task_on_branch_when_docs_tasklog_folder_was_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = std::fs::canonicalize(dir.path()).unwrap();
        let gh = tmp.join("gh");
        let repo = gh.join("r1");
        let tl_dir = repo.join("docs/tasklog/2026-11-01");
        std::fs::create_dir_all(&tl_dir).unwrap();
        let git_run = |args: &[&str]| {
            let o = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("HOME", &tmp)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(
                o.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&o.stderr)
            );
        };
        git_run(&["init", "-q"]);
        let t = tl_dir.join("090000-baba-y.yaml");
        let id = "20261101-090000-baba-y";
        std::fs::write(
            &t,
            format!(
                "id: {id}\ntitle: T {id}\nas_of: 2026-11-01T09:00:00+00:00\nresults:\n  - done\n"
            ),
        )
        .unwrap();
        git_run(&["add", "."]);
        git_run(&["commit", "-qm", "keep on branch"]);
        git_run(&["branch", "topic"]);
        let home = tmp.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[upkeep]\ntasklog_roots = [\"{}\"]\nhandoff_dirs = []\n",
                gh.display()
            ),
        )
        .unwrap();
        let h = home.to_str().unwrap();
        run_import("tasklog", t.to_str().unwrap(), false, false, Some(h)).unwrap();
        std::fs::remove_dir_all(repo.join("docs/tasklog")).unwrap();
        git_run(&["add", "-A"]);
        git_run(&["commit", "-qm", "drop docs/tasklog on main"]);
        let cfg = load_config_value(Some(h)).unwrap();
        let c = retire_missing(&home, &cfg, false).unwrap();
        assert_eq!(
            (
                c["candidates"],
                c["retired"],
                c["on_branch"],
                c["no_folder"]
            ),
            (1, 0, 1, 0)
        );
    }

    #[test]
    fn retire_missing_fails_closed_when_git_errors_with_dot_git_present() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = std::fs::canonicalize(dir.path()).unwrap();
        let gh = tmp.join("gh");
        let repo = gh.join("r1");
        let tl_dir = repo.join("docs/tasklog/2026-11-01");
        std::fs::create_dir_all(&tl_dir).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let home = tmp.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[upkeep]\ntasklog_roots = [\"{}\"]\nhandoff_dirs = []\n",
                gh.display()
            ),
        )
        .unwrap();
        let t = tl_dir.join("090000-baba-y.yaml");
        let id = "20261101-090000-baba-y";
        std::fs::write(
            &t,
            format!(
                "id: {id}\ntitle: T {id}\nas_of: 2026-11-01T09:00:00+00:00\nresults:\n  - done\n"
            ),
        )
        .unwrap();
        let h = home.to_str().unwrap();
        run_import("tasklog", t.to_str().unwrap(), false, false, Some(h)).unwrap();
        std::fs::remove_dir_all(repo.join("docs/tasklog")).unwrap();
        let cfg = load_config_value(Some(h)).unwrap();
        let err = retire_missing(&home, &cfg, false).unwrap_err();
        assert!(err.msg.contains("git rev-parse failed"), "{}", err.msg);
        let conn = connect(&home.join("memory.db").to_string_lossy(), None).unwrap();
        let status: String = conn
            .query_row("SELECT status FROM items WHERE kind = 'task'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(status, "active");
    }

    #[test]
    fn retire_missing_prefers_nested_git_repo_over_plain_container_dir() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = std::fs::canonicalize(dir.path()).unwrap();
        let gh = tmp.join("gh");
        let repo = gh.join("acme/acme");
        let tl_dir = repo.join("docs/tasklog/2026-11-01");
        std::fs::create_dir_all(&tl_dir).unwrap();
        let git_run = |cwd: &Path, args: &[&str]| {
            let o = std::process::Command::new("git")
                .args(args)
                .current_dir(cwd)
                .env("HOME", &tmp)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(
                o.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&o.stderr)
            );
        };
        git_run(&repo, &["init", "-q"]);
        let t = tl_dir.join("090000-baba-y.yaml");
        let id = "20261101-090000-baba-y";
        std::fs::write(
            &t,
            format!(
                "id: {id}\ntitle: T {id}\nas_of: 2026-11-01T09:00:00+00:00\nresults:\n  - done\n"
            ),
        )
        .unwrap();
        git_run(&repo, &["add", "."]);
        git_run(&repo, &["commit", "-qm", "keep on branch"]);
        git_run(&repo, &["branch", "topic"]);
        let home = tmp.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[upkeep]\ntasklog_roots = [\"{}\"]\nhandoff_dirs = []\n",
                gh.display()
            ),
        )
        .unwrap();
        let h = home.to_str().unwrap();
        run_import("tasklog", t.to_str().unwrap(), false, false, Some(h)).unwrap();
        std::fs::remove_dir_all(repo.join("docs/tasklog")).unwrap();
        git_run(&repo, &["add", "-A"]);
        git_run(&repo, &["commit", "-qm", "drop docs/tasklog on main"]);
        let cfg = load_config_value(Some(h)).unwrap();
        let c = retire_missing(&home, &cfg, false).unwrap();
        assert_eq!(
            (
                c["candidates"],
                c["retired"],
                c["on_branch"],
                c["no_folder"]
            ),
            (1, 0, 1, 0)
        );
    }
}
