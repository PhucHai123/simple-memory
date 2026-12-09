use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

use crate::cli::query::shlex_quote;
use crate::config::{
    Aliases, aliases_val, db_path_for, home_dir_for, load_config_value, repo_roots_val,
};
use crate::core::item::Item;
use crate::core::json::loads_lenient;
use crate::core::path::{
    expand_tilde, glob_pattern, read_text_strict, resolve_path, rglob_suffix, sorted_pathbufs,
};
use crate::core::redact::redact_for_store;
use crate::core::tags::has_retired_tag;
use crate::core::text::char_slice;
use crate::error::{Base, SmError};
use crate::py::value::PyValue;
use crate::service::backup::auto_backups;
use crate::service::import_::{
    CopyKey, OnePerSource, automemory_without_file, cfg_get_val, cfg_on_val, cfg2_val, path_of_val,
    plan_automemory, roots_of_val, toml_iterate,
};
use crate::sources::automemory::SOURCE_PREFIX;
use crate::sources::handoff::parse_handoff_file;
use crate::sources::tasklog::{infer_tasklog_repo, parse_tasklog_file};
use crate::store::connect::connect;
use crate::store::items::{
    CheckResult, FileRow, check_and_rebuild, file_backed, file_items_are_current, file_row_holds,
    fill_refs,
};

const TASKLOG_GLOBS: [&str; 3] = ["*/docs/tasklog", "*/*/docs/tasklog", "*/*/*/docs/tasklog"];

/// A linked worktree's `.git` file points into `.git/worktrees/`; a
/// submodule's into `modules/`.
pub fn in_worktree(path: &Path, root: &Path) -> Result<bool, SmError> {
    for d in path.ancestors() {
        let marker = d.join(".git");
        if marker.is_file() && read_text_strict(&marker)?.contains("/worktrees/") {
            return Ok(true);
        }
        if d == root {
            return Ok(false);
        }
    }
    Ok(false)
}

fn tasklog_files(root: &Path) -> Result<Vec<PathBuf>, SmError> {
    let mut files = Vec::new();
    for pattern in TASKLOG_GLOBS {
        for d in glob_pattern(root, pattern)? {
            let checkout = d.parent().and_then(Path::parent).unwrap_or(root);
            if in_worktree(checkout, root)? {
                continue;
            }
            files.extend(glob_pattern(&d, "*/*.yaml")?);
        }
    }
    Ok(files)
}

/// The fix a missing `[upkeep]` folder entry names; see `is_missing_entry`.
pub const FIX_ENTRY: &str = "; fix or remove it in [upkeep] ";

/// `Path(raw).expanduser().resolve()` of an `[upkeep] <key>` entry, which must be a folder; a
/// missing one names the key and the config file to fix.
fn config_dir(raw: &toml::Value, key: &str, home: Option<&str>) -> Result<PathBuf, SmError> {
    let p = path_of_val(raw)?;
    let root = resolve_path(&expand_tilde(&p.to_string_lossy())?)?;
    if !root.is_dir() {
        let cfg = home_dir_for(home)?.join("config.toml");
        return Err(SmError::new(
            Base::Os,
            "FileNotFoundError",
            format!(
                "upkeep.{key} entry not found: {}{FIX_ENTRY}{key} in {}",
                root.display(),
                cfg.display()
            ),
        ));
    }
    Ok(root)
}

/// Is this a missing `[upkeep]` folder entry? Its message says what to fix, so catch-up shows
/// it without the class name.
pub fn is_missing_entry(e: &SmError) -> bool {
    e.is(Base::Os) && e.msg.contains(FIX_ENTRY)
}

/// One line for each `tasklog_roots` entry that holds `docs/tasklog` itself: the scan looks for
/// `docs/tasklog` one to three folders below a root, so it finds none of that repo's task logs.
pub fn repo_folder_roots_val(cfg: &toml::Value) -> Result<Vec<String>, SmError> {
    let mut lines = Vec::new();
    for raw in toml_iterate(cfg_get_val(cfg_get_val(cfg, "upkeep")?, "tasklog_roots")?)? {
        let p = path_of_val(&raw)?;
        let root = resolve_path(&expand_tilde(&p.to_string_lossy())?)?;
        if root.join("docs/tasklog").is_dir() {
            let parent = root
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            lines.push(format!(
                "{} is a repo folder: tasklog_roots takes the folder above it (set \"{parent}\")",
                root.display(),
            ));
        }
    }
    Ok(lines)
}

/// Stream C boundary wrapper taking `&PyValue` (called by `cli/doctor.rs` and `cli/import.rs`).
pub fn repo_folder_roots(cfg: &PyValue) -> Result<Vec<String>, SmError> {
    repo_folder_roots_val(&crate::config::py_to_toml(cfg)?)
}

/// `tasklog_repo_dirs(roots, repo_aliases)`: repo key -> main checkout for each `docs/tasklog`
/// folder the scan finds (worktrees skipped).
pub fn tasklog_repo_dirs(
    roots: &toml::Value,
    repo_aliases: &Aliases,
    home: Option<&str>,
) -> Result<IndexMap<String, PathBuf>, SmError> {
    let mut found: IndexMap<String, PathBuf> = IndexMap::new();
    for raw_root in toml_iterate(roots)? {
        let root = config_dir(&raw_root, "tasklog_roots", home)?;
        for pattern in TASKLOG_GLOBS {
            for d in glob_pattern(&root, pattern)? {
                let checkout = d
                    .parent()
                    .and_then(Path::parent)
                    .unwrap_or(&root)
                    .to_path_buf();
                if !in_worktree(&checkout, &root)? {
                    let repo = infer_tasklog_repo(&d.join("x").to_string_lossy())?;
                    let key = repo_aliases.get(&repo).cloned().unwrap_or(repo);
                    found.entry(key).or_insert(checkout);
                }
            }
        }
    }
    Ok(found)
}

/// Fallback repo checkout lookup under `tasklog_roots` when `docs/tasklog` was removed from `repo`.
pub fn find_repo_dir(
    roots: &toml::Value,
    repo_aliases: &Aliases,
    home: Option<&str>,
    repo: &str,
) -> Result<Option<PathBuf>, SmError> {
    if repo.is_empty()
        || repo == "unassigned"
        || repo == "global"
        || repo == "."
        || repo == ".."
        || repo.contains('/')
    {
        return Ok(None);
    }
    let mut names = vec![repo.to_string()];
    let mut alias_keys: Vec<String> = repo_aliases
        .iter()
        .filter(|(k, v)| *v == repo && *k != repo && !k.is_empty() && !k.contains('/'))
        .map(|(k, _)| k.clone())
        .collect();
    alias_keys.sort();
    names.extend(alias_keys);
    let mut fallback: Option<PathBuf> = None;
    for raw_root in toml_iterate(roots)? {
        let root = config_dir(&raw_root, "tasklog_roots", home)?;
        for name in &names {
            let d = root.join(name);
            if d.is_dir() && !in_worktree(&d, &root)? {
                if d.join(".git").symlink_metadata().is_ok() {
                    return Ok(Some(d));
                }
                fallback.get_or_insert(d);
            }
        }
        for pat_prefix in ["*", "*/*"] {
            for parent in glob_pattern(&root, pat_prefix)? {
                if !parent.is_dir() {
                    continue;
                }
                for name in &names {
                    let d = parent.join(name);
                    if d.is_dir()
                        && d.join(".git").symlink_metadata().is_ok()
                        && !in_worktree(&d, &root)?
                    {
                        return Ok(Some(d));
                    }
                }
            }
        }
    }
    Ok(fallback)
}

/// The dict `import_lag` returns.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImportLag {
    pub tasklog_files: i64,
    pub handoff_files: i64,
    pub not_stored: Vec<String>,
    pub unreadable: Vec<String>,
    pub stored_tasks_without_file: Vec<String>,
}

/// `sorted(set(paths))`.
fn sorted_unique(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let unique: Vec<PathBuf> = paths
        .into_iter()
        .filter(|p| seen.insert(p.to_string_lossy().into_owned()))
        .collect();
    sorted_pathbufs(unique)
}

/// A task log or handoff the parser refused, as doctor lists it: an error raised while reading,
/// parsing or converting one file is that file's problem, never the end of the scan.
fn unreadable_row(f: &Path, e: &SmError) -> String {
    let msg = e.msg.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("{}: {}", f.display(), char_slice(&msg, None, Some(160)))
}

/// `import_lag(conn, full_cfg)`: task logs and handoffs on disk with no stored item.
pub fn import_lag(
    conn: &Connection,
    full_cfg: &toml::Value,
    home: Option<&str>,
) -> Result<ImportLag, SmError> {
    Ok(import_lag_by_repo(conn, full_cfg, home)?.0)
}

/// `import_lag`, and the (repo, source) of each active task item whose repo has no file with
/// its task id: one task id in two repos is two items, so a file in one repo does not keep the
/// other repo's item.
pub(crate) fn import_lag_by_repo(
    conn: &Connection,
    full_cfg: &toml::Value,
    home: Option<&str>,
) -> Result<(ImportLag, Vec<(String, String)>), SmError> {
    let cfg = cfg_get_val(full_cfg, "upkeep")?;
    cfg_get_val(full_cfg, "repo_aliases")?;
    let al = aliases_val(full_cfg);
    let repos = repo_roots_val(full_cfg)?;
    let stored = "i.status = 'active' OR i.superseded_by IS NOT NULL OR i.tags LIKE '%retired:%'";
    let mut stmt = conn.prepare(&format!(
        "SELECT i.repo, i.source, i.status, i.superseded_by, i.tags, i.content_hash, \
         ifnull(b.source = i.source AND b.repo != i.repo, 0), i.title, i.tag, i.evidence, \
         i.as_of, i.refs FROM items i \
         LEFT JOIN items b ON b.id = i.superseded_by WHERE {stored}"
    ))?;
    let mut active_hashes: HashMap<(String, String, String), FileRow> = HashMap::new();
    let mut active_sources: HashSet<(String, String)> = HashSet::new();
    let mut stored_hashes: HashSet<(String, String, String)> = HashSet::new();
    let mut known_stored_sources: HashSet<String> = HashSet::new();
    {
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let repo: String = r.get(0)?;
            let source: String = r.get(1)?;
            let status: String = r.get(2)?;
            let superseded_by: Option<String> = r.get(3)?;
            let tags: String = r.get(4)?;
            let hash: String = r.get(5)?;
            let hidden: bool = r.get(6)?;
            let key = (repo.clone(), source.clone(), hash);
            if status == "active" {
                let row = FileRow {
                    title: r.get(7)?,
                    tags: tags.clone(),
                    tag: r.get(8)?,
                    evidence: r.get(9)?,
                    as_of: r.get(10)?,
                    refs: r.get(11)?,
                };
                active_hashes.insert(key.clone(), row);
                active_sources.insert((repo.clone(), source.clone()));
            }
            if status == "active" || (superseded_by.is_some() && !hidden) || has_retired_tag(&tags)
            {
                if repo != "unassigned" && file_backed(&source) {
                    known_stored_sources.insert(source);
                }
                stored_hashes.insert(key);
            }
        }
    }
    let is_stored = |repo: &str, source: &str, red: &Item| {
        if repo == "unassigned" && file_backed(source) && known_stored_sources.contains(source) {
            return true;
        }
        let key = (
            repo.to_string(),
            source.to_string(),
            red.content_hash.clone(),
        );
        if active_sources.contains(&(repo.to_string(), source.to_string())) {
            active_hashes
                .get(&key)
                .is_some_and(|row| file_row_holds(row, red))
        } else {
            stored_hashes.contains(&key)
        }
    };
    let active_tasks: Vec<(String, String)> = active_sources
        .iter()
        .filter(|(_, source)| source.starts_with("task:"))
        .cloned()
        .collect();
    let mut lag = ImportLag::default();
    let mut seen_tasks: HashSet<(String, String)> = HashSet::new();
    let mut tl_files = Vec::new();
    for raw_root in toml_iterate(cfg_get_val(cfg, "tasklog_roots")?)? {
        let root = config_dir(&raw_root, "tasklog_roots", home)?;
        tl_files.extend(tasklog_files(&root)?);
    }
    let tl_files = sorted_unique(tl_files);
    let mut pick: OnePerSource<bool> = OnePerSource::default();
    let mut offer = |f: &Path, mut item: Item| {
        if let Some(r) = al.get(&item.repo) {
            item.repo = r.clone();
        }
        let stored = || is_stored(&item.repo, &item.source, &redact_for_store(&item, None));
        let key = CopyKey::of(f.to_path_buf(), &item);
        pick.offer(item.repo.clone(), item.source.clone(), key, stored);
    };
    for f in &tl_files {
        match parse_tasklog_file(&f.to_string_lossy()) {
            Ok(it) => offer(f, it),
            Err(e) => lag.unreadable.push(unreadable_row(f, &e)),
        }
    }
    let mut ho_files = Vec::new();
    for raw_dir in toml_iterate(cfg_get_val(cfg, "handoff_dirs")?)? {
        let hdir = config_dir(&raw_dir, "handoff_dirs", home)?;
        ho_files.extend(rglob_suffix(&hdir, ".md")?);
    }
    let ho_files = sorted_unique(ho_files);
    for f in &ho_files {
        match parse_handoff_file(&f.to_string_lossy(), Some(&repos)) {
            Ok(it) => offer(f, it),
            Err(e) => lag.unreadable.push(unreadable_row(f, &e)),
        }
    }
    for ((repo, source), key, stored) in pick.into_kept() {
        if !stored {
            lag.not_stored.push(key.path.to_string_lossy().into_owned());
        }
        if source.starts_with("task:") {
            seen_tasks.insert((repo, source));
        }
    }
    lag.tasklog_files = tl_files.len() as i64;
    lag.handoff_files = ho_files.len() as i64;
    let mut gone: Vec<(String, String)> = active_tasks
        .into_iter()
        .filter(|key| !seen_tasks.contains(key))
        .collect();
    gone.sort();
    let mut sources: Vec<String> = gone.iter().map(|(_, source)| source.clone()).collect();
    sources.sort();
    sources.dedup();
    lag.stored_tasks_without_file = sources;
    Ok((lag, gone))
}

/// The dict `_automemory_lag` returns; `None` is `{"automemory_off": True}`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AutomemoryLag {
    pub automemory_files: i64,
    pub automemory_not_stored: Vec<String>,
    pub automemory_stored_without_file: Vec<String>,
    pub automemory_unmapped: Vec<String>,
    pub automemory_unreadable: Vec<String>,
}

/// Auto-memory files whose item is not current, items whose file
/// is gone; None when `[automemory] enabled = false`.
fn automemory_lag(conn: &Connection, cfg: &toml::Value) -> Result<Option<AutomemoryLag>, SmError> {
    if !cfg_on_val(cfg, "automemory", "enabled")? {
        return Ok(None);
    }
    let raw = path_of_val(cfg2_val(cfg, "automemory", "root")?)?;
    let root = expand_tilde(&raw.to_string_lossy())?;
    let plan = plan_automemory(&root, &aliases_val(cfg), &roots_of_val(cfg)?)?;
    let current =
        file_items_are_current(conn, SOURCE_PREFIX, plan.items.iter().map(|(_, item)| item))?;
    let not_stored = plan
        .items
        .iter()
        .zip(current)
        .filter(|(_, current)| !current)
        .map(|((mf, _), _)| mf.path.as_str().to_string())
        .collect();
    Ok(Some(AutomemoryLag {
        automemory_files: plan.sources.len() as i64,
        automemory_not_stored: not_stored,
        automemory_stored_without_file: automemory_without_file(conn, &plan)?
            .into_iter()
            .map(|(_, s, _)| s)
            .collect(),
        automemory_unmapped: plan.unmapped,
        automemory_unreadable: plan.unreadable,
    }))
}

/// Native `last_catchup`: the last row of catchup.log as `serde_json::Value`, or None.
pub fn last_catchup_json(home: Option<&str>) -> Result<Option<Value>, SmError> {
    let log = home_dir_for(home)?.join("catchup.log");
    if !log.is_file() {
        return Ok(None);
    }
    let text = read_text_strict(&log)?;
    // `for line in fh: last = line`: the last line, its `\n` included
    let body = text.strip_suffix('\n').unwrap_or(&text);
    let last = body.rfind('\n').map_or(text.as_str(), |i| &text[i + 1..]);
    if last.is_empty() {
        return Ok(None);
    }
    match loads_lenient(last) {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.class == "JSONDecodeError" => Ok(Some(json!({
            "ok": false,
            "ts": "unknown",
            "parts": {"log": {"error": "last catchup.log row is not JSON"}},
        }))),
        Err(e) => Err(e),
    }
}

/// The dict `run_doctor` returns, as the CLI reads it.
/// `lag.2` carries `Option<PyValue>` for Stream C's `cli/doctor.rs`.
#[derive(Clone, Debug, PartialEq)]
pub struct DoctorResult {
    pub check: CheckResult,
    pub refs: IndexMap<&'static str, i64>,
    pub lag: Option<(ImportLag, Option<AutomemoryLag>, Option<PyValue>)>,
    pub dry_run: bool,
}

/// `run_doctor(rebuild_fts=..., backfill_refs=..., dry_run=..., imports=..., home=...)`.
pub fn run_doctor(
    rebuild_fts: bool,
    backfill_refs: bool,
    dry_run: bool,
    imports: bool,
    home: Option<&str>,
) -> Result<DoctorResult, SmError> {
    if dry_run && !backfill_refs {
        return Err(SmError::value("--dry-run applies to --backfill-refs only"));
    }
    let cfg = load_config_value(home)?;
    let conn = connect(&db_path_for(home)?.to_string_lossy(), None)?;
    let refs = if backfill_refs {
        fill_refs(&conn, dry_run)?
    } else {
        IndexMap::new()
    };
    let lag = if imports {
        let il = import_lag(&conn, &cfg, home)?;
        let am = automemory_lag(&conn, &cfg)?;
        // Stream C boundary: cli/doctor.rs reads last_catchup as Option<PyValue>.
        let last = last_catchup_json(home)?.map(|v| crate::py::json::from_json(&v));
        Some((il, am, last))
    } else {
        None
    };
    let check = check_and_rebuild(&conn, rebuild_fts)?;
    Ok(DoctorResult {
        check,
        refs,
        lag,
        dry_run,
    })
}

/// Does the error carry SQLite's text for a damaged file (SQLITE_CORRUPT, SQLITE_NOTADB)?
pub fn is_damaged(e: &SmError) -> bool {
    e.is(Base::Sqlite)
        && e.class == "DatabaseError"
        && ["malformed", "not a database", "vtable constructor failed"]
            .iter()
            .any(|w| e.msg.contains(w))
}

fn passes_quick_check(db: impl AsRef<Path>, flags: OpenFlags) -> bool {
    Connection::open_with_flags(db, flags)
        .and_then(|c| c.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0)))
        .is_ok_and(|v| v == "ok")
}

/// What to do after an `is_damaged` error: the newest backup that passes `quick_check` and the
/// two steps that put it in place, or that there is none. Nothing when memory.db passes
/// `quick_check`, since the error then came from another file.
pub fn restore_steps(home: Option<&str>) -> Result<Vec<String>, SmError> {
    let h = home_dir_for(home)?;
    let db = h.join("memory.db");
    if passes_quick_check(&db, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        return Ok(Vec::new());
    }
    let (found, bdir) = (auto_backups(home)?, h.join("backups"));
    // A copy is in WAL mode, so a plain read-only open leaves -wal and -shm files beside it;
    // `immutable=1` reads the file alone and writes nothing.
    let ro = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
    let uri = |p: &Path| {
        let path = p
            .to_string_lossy()
            .replace('%', "%25")
            .replace('?', "%3f")
            .replace('#', "%23");
        format!("file:{path}?mode=ro&immutable=1")
    };
    let good: Vec<&PathBuf> = found
        .iter()
        .rev()
        .filter(|p| passes_quick_check(uri(p), ro))
        .collect();
    // an empty copy restores nothing, so an older copy that holds items wins over it
    let holds_items = |p: &Path| {
        Connection::open_with_flags(uri(p), ro)
            .and_then(|c| c.query_row("SELECT count(*) FROM items", [], |r| r.get::<_, i64>(0)))
            .is_ok_and(|n| n > 0)
    };
    let full = good.iter().copied().find(|p| holds_items(p));
    let Some(backup) = full.or(good.first().copied()) else {
        return Ok(vec![if found.is_empty() {
            format!(
                "{} looks damaged and {} holds no backup to restore",
                db.display(),
                bdir.display()
            )
        } else {
            format!(
                "{} looks damaged and no backup in {} passes quick_check",
                db.display(),
                bdir.display()
            )
        }]);
    };
    let aside = h.join("damaged");
    let q = |p: &Path| shlex_quote(&p.to_string_lossy());
    // name the item rule only when it passed over a newer empty copy
    let which = if good.first() == Some(&backup) {
        "the newest backup that passes quick_check"
    } else {
        "the newest backup that passes quick_check and holds items"
    };
    Ok(vec![
        format!(
            "{} looks damaged; to restore {which}, {}:",
            db.display(),
            backup.display()
        ),
        format!(
            "  1. mkdir -p {} && mv {}/memory.db* {}/",
            q(&aside),
            q(&h),
            q(&aside)
        ),
        format!("  2. cp {} {}", q(backup), q(&db)),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::json::dumps_spaced;

    fn home_with_log(text: &[u8]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("catchup.log"), text).unwrap();
        dir
    }

    #[test]
    fn restore_steps_skip_an_empty_backup_when_an_older_one_holds_items() {
        let dir = tempfile::tempdir().unwrap();
        let h = dir.path();
        std::fs::write(h.join("memory.db"), b"not a database at all").unwrap();
        std::fs::create_dir(h.join("backups")).unwrap();
        let make = |name: &str, rows: i64| {
            let c = Connection::open(h.join("backups").join(name)).unwrap();
            c.execute_batch("CREATE TABLE items (id TEXT)").unwrap();
            for i in 0..rows {
                c.execute("INSERT INTO items VALUES (?1)", [i.to_string()])
                    .unwrap();
            }
        };
        make("memory-20261101-000000-auto.db", 3);
        make("memory-20261102-000000-auto.db", 0);
        let steps = restore_steps(h.to_str()).unwrap();
        assert!(
            steps[0].ends_with("memory-20261101-000000-auto.db:"),
            "{steps:?}"
        );
        assert!(steps[0].contains("holds items"), "{steps:?}");
        // every backup empty: the newest that passes quick_check, as before
        std::fs::remove_file(h.join("backups/memory-20261101-000000-auto.db")).unwrap();
        let steps = restore_steps(h.to_str()).unwrap();
        assert!(
            steps[0].ends_with("memory-20261102-000000-auto.db:"),
            "{steps:?}"
        );
        assert!(!steps[0].contains("holds items"), "{steps:?}");
    }

    #[test]
    fn restore_steps_are_empty_when_the_store_passes_quick_check() {
        let dir = tempfile::tempdir().unwrap();
        let h = dir.path();
        Connection::open(h.join("memory.db"))
            .unwrap()
            .execute_batch("CREATE TABLE items (id TEXT)")
            .unwrap();
        std::fs::create_dir(h.join("backups")).unwrap();
        let c = Connection::open(h.join("backups/memory-20261101-000000-auto.db")).unwrap();
        c.execute_batch("CREATE TABLE items (id TEXT); INSERT INTO items VALUES ('a')")
            .unwrap();
        assert_eq!(restore_steps(h.to_str()).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn last_catchup_reads_the_last_line() {
        let dir = home_with_log(b"{\"ok\": true}\n{\"ok\": false, \"ts\": \"t\"}\n");
        let v = last_catchup_json(dir.path().to_str()).unwrap().unwrap();
        assert_eq!(dumps_spaced(&v), "{\"ok\": false, \"ts\": \"t\"}");
    }

    #[test]
    fn last_catchup_of_a_bad_row_or_no_log() {
        let dir = home_with_log(b"{\"ok\": true}\nnot json\n");
        let v = last_catchup_json(dir.path().to_str()).unwrap().unwrap();
        assert_eq!(
            dumps_spaced(&v),
            "{\"ok\": false, \"ts\": \"unknown\", \"parts\": {\"log\": {\"error\": \"last catchup.log row is not JSON\"}}}"
        );
        let empty = home_with_log(b"");
        assert_eq!(last_catchup_json(empty.path().to_str()).unwrap(), None);
        let none = tempfile::tempdir().unwrap();
        assert_eq!(last_catchup_json(none.path().to_str()).unwrap(), None);
    }

    #[test]
    fn dry_run_needs_backfill_refs() {
        let dir = tempfile::tempdir().unwrap();
        let e = run_doctor(false, false, true, false, dir.path().to_str()).unwrap_err();
        assert_eq!(
            e.python_text(),
            "ValueError: --dry-run applies to --backfill-refs only"
        );
    }

    #[test]
    fn worktree_marker_is_found_up_to_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let wt = root.join("wt");
        std::fs::create_dir_all(wt.join("docs")).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: /x/.git/worktrees/wt\n").unwrap();
        assert!(in_worktree(&wt.join("docs"), root).unwrap());
        std::fs::write(wt.join(".git"), "gitdir: /x/.git/modules/wt\n").unwrap();
        assert!(!in_worktree(&wt.join("docs"), root).unwrap());
    }

    #[test]
    fn find_repo_dir_handles_nested_worktree_aliases_and_plain_container() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = std::fs::canonicalize(dir.path()).unwrap();
        let gh = tmp.join("gh");
        let gh2 = tmp.join("gh2");
        std::fs::create_dir_all(&gh).unwrap();
        std::fs::create_dir_all(&gh2).unwrap();

        let nested = gh.join("acme/acme");
        std::fs::create_dir_all(nested.join(".git")).unwrap();

        let wt_beta = gh.join("beta");
        std::fs::create_dir_all(&wt_beta).unwrap();
        std::fs::write(wt_beta.join(".git"), "gitdir: /x/.git/worktrees/beta\n").unwrap();
        let deep_beta = gh.join("org/group/beta");
        std::fs::create_dir_all(deep_beta.join(".git")).unwrap();

        let alias_gamma = gh.join("team/old-gamma");
        std::fs::create_dir_all(alias_gamma.join(".git")).unwrap();

        let plain = gh.join("plain-only");
        std::fs::create_dir_all(&plain).unwrap();

        let shadow = gh.join("shadow");
        std::fs::create_dir_all(&shadow).unwrap();
        let real_shadow = gh2.join("shadow");
        std::fs::create_dir_all(real_shadow.join(".git")).unwrap();

        let roots = toml::Value::Array(vec![
            toml::Value::String(gh.to_string_lossy().into_owned()),
            toml::Value::String(gh2.to_string_lossy().into_owned()),
        ]);
        let mut al = Aliases::new();
        al.insert("old-gamma".into(), "gamma".into());

        assert_eq!(
            find_repo_dir(&roots, &al, None, "acme").unwrap().unwrap(),
            nested
        );
        assert_eq!(
            find_repo_dir(&roots, &al, None, "beta").unwrap().unwrap(),
            deep_beta
        );
        assert_eq!(
            find_repo_dir(&roots, &al, None, "gamma").unwrap().unwrap(),
            alias_gamma
        );
        assert_eq!(
            find_repo_dir(&roots, &al, None, "shadow").unwrap().unwrap(),
            real_shadow
        );
        assert_eq!(
            find_repo_dir(&roots, &al, None, "plain-only")
                .unwrap()
                .unwrap(),
            plain
        );
        assert_eq!(find_repo_dir(&roots, &al, None, "bad[name").unwrap(), None);
    }
}
