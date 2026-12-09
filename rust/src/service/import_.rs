use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use rusqlite::Connection;

use crate::config::{
    Aliases, aliases_val, db_path_for, load_config_value, project_dir_repo, repo_roots_val,
    resolve_repo, roots_val,
};
use crate::core::item::Item;
use crate::core::path::{expand_tilde, file_name_str, normalize_path, path_mtime};
use crate::core::redact::redact_text;
use crate::core::text::{char_slice, format_float, quote_str};
use crate::error::SmError;
use crate::py::path::PyPath;
use crate::py::value::{PyValue, type_name};
use crate::sources::PathScan;
use crate::sources::automemory::{
    MemoryFile, SOURCE_PREFIX, discover, parse_memory_file, to_item, transcript_cwd,
};
use crate::sources::handoff::load_handoffs;
use crate::sources::proposal::load_proposals_with_rejects;
use crate::sources::tasklog::load_tasklogs;
use crate::store::connect::{connect, execute_waiting_for_lock};
use crate::store::items::{put_items_batch, retire_item, sync_source_items};

// ---------------------------------------------------------------- config values

/// Stream C boundary helper: `cfg[key]` on a `PyValue` config (called by `cli/backup.rs`).
pub(crate) fn cfg_get<'a>(v: &'a PyValue, key: &str) -> Result<&'a PyValue, SmError> {
    match v {
        PyValue::Dict(d) => crate::sources::dict_get(d, key).ok_or_else(|| SmError::key(key)),
        other => Err(SmError::type_(format!(
            "'{}' object is not subscriptable",
            type_name(other)
        ))),
    }
}

pub(crate) fn toml_type_name(v: &toml::Value) -> &'static str {
    match v {
        toml::Value::String(_) => "str",
        toml::Value::Integer(_) => "int",
        toml::Value::Float(_) => "float",
        toml::Value::Boolean(_) => "bool",
        toml::Value::Datetime(_) => "datetime",
        toml::Value::Array(_) => "list",
        toml::Value::Table(_) => "dict",
    }
}

pub(crate) fn toml_py_str(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => s.clone(),
        toml::Value::Boolean(true) => "True".into(),
        toml::Value::Boolean(false) => "False".into(),
        toml::Value::Integer(i) => i.to_string(),
        toml::Value::Float(x) => format_float(*x),
        toml::Value::Datetime(d) => d.to_string(),
        other => other.to_string(),
    }
}

pub(crate) fn toml_truthy(v: &toml::Value) -> bool {
    match v {
        toml::Value::Boolean(b) => *b,
        toml::Value::Integer(i) => *i != 0,
        toml::Value::Float(x) => *x != 0.0,
        toml::Value::String(s) => !s.is_empty(),
        toml::Value::Array(a) => !a.is_empty(),
        toml::Value::Table(t) => !t.is_empty(),
        toml::Value::Datetime(_) => true,
    }
}

pub(crate) fn toml_iterate(v: &toml::Value) -> Result<Vec<toml::Value>, SmError> {
    match v {
        toml::Value::Array(a) => Ok(a.clone()),
        toml::Value::Table(t) => Ok(t.keys().cloned().map(toml::Value::String).collect()),
        toml::Value::String(s) => Ok(s
            .chars()
            .map(|c| toml::Value::String(c.to_string()))
            .collect()),
        other => Err(SmError::type_(format!(
            "'{}' object is not iterable",
            toml_type_name(other)
        ))),
    }
}

/// `cfg[key]` on a loaded `toml::Value` config section: a missing key is KeyError.
pub(crate) fn cfg_get_val<'a>(v: &'a toml::Value, key: &str) -> Result<&'a toml::Value, SmError> {
    match v {
        toml::Value::Table(t) => t.get(key).ok_or_else(|| SmError::key(key)),
        other => Err(SmError::type_(format!(
            "'{}' object is not subscriptable",
            toml_type_name(other)
        ))),
    }
}

/// `cfg[a][b]`.
pub(crate) fn cfg2_val<'a>(
    cfg: &'a toml::Value,
    a: &str,
    b: &str,
) -> Result<&'a toml::Value, SmError> {
    cfg_get_val(cfg_get_val(cfg, a)?, b)
}

/// `bool(cfg[a][b])`.
pub(crate) fn cfg_on_val(cfg: &toml::Value, a: &str, b: &str) -> Result<bool, SmError> {
    Ok(toml_truthy(cfg2_val(cfg, a, b)?))
}

/// Python `float(v)` of a config value.
pub(crate) fn float_of_val(v: &toml::Value) -> Result<f64, SmError> {
    match v {
        toml::Value::Boolean(b) => Ok(if *b { 1.0 } else { 0.0 }),
        toml::Value::Float(x) => Ok(*x),
        toml::Value::Integer(i) => Ok(*i as f64),
        toml::Value::String(s) => s.trim().parse::<f64>().map_err(|_| {
            SmError::value(format!(
                "could not convert string to float: {}",
                quote_str(s)
            ))
        }),
        other => Err(SmError::type_(format!(
            "float() argument must be a string or a real number, not '{}'",
            toml_type_name(other)
        ))),
    }
}

/// Python `int(v)` of a config value, as an i64.
pub(crate) fn int_of_val(v: &toml::Value) -> Result<i64, SmError> {
    match v {
        toml::Value::Boolean(b) => Ok(i64::from(*b)),
        toml::Value::Integer(i) => Ok(*i),
        toml::Value::Float(x) => {
            if x.is_nan() {
                return Err(SmError::value("cannot convert float NaN to integer"));
            }
            if x.is_infinite() {
                return Err(SmError::overflow(
                    "cannot convert float infinity to integer",
                ));
            }
            Ok(x.trunc() as i64)
        }
        toml::Value::String(s) => s.trim().parse::<i64>().map_err(|_| {
            SmError::value(format!(
                "invalid literal for int() with base 10: {}",
                quote_str(s)
            ))
        }),
        other => Err(SmError::type_(format!(
            "int() argument must be a string, a bytes-like object or a real number, not '{}'",
            toml_type_name(other)
        ))),
    }
}

/// `Path(v)` of a config value: only a str makes a path.
pub(crate) fn path_of_val(v: &toml::Value) -> Result<PathBuf, SmError> {
    match v {
        toml::Value::String(s) => Ok(normalize_path(s)),
        other => Err(SmError::type_(format!(
            "argument should be a str or an os.PathLike object where __fspath__ returns a str, not '{}'",
            toml_type_name(other)
        ))),
    }
}

/// `cfg["repos"]["roots"]` as the str list the plan takes.
pub(crate) fn roots_of_val(cfg: &toml::Value) -> Result<Vec<String>, SmError> {
    cfg2_val(cfg, "repos", "roots")?;
    roots_val(cfg)
}

// ---------------------------------------------------------------- run_import

/// `alias_repos(items, repo_aliases)`: each item's repo through `[repo_aliases]`.
pub fn alias_repos(mut items: Vec<Item>, repo_aliases: &Aliases) -> Vec<Item> {
    for it in &mut items {
        if let Some(r) = repo_aliases.get(&it.repo) {
            it.repo = r.clone();
        }
    }
    items
}

/// The as_of a task log or handoff states; none when it came from the file's mtime.
fn stated_as_of(item: &Item) -> Option<&str> {
    let from_mtime = item.tags.split(',').any(|t| t.trim() == "as_of:mtime");
    (!from_mtime).then_some(item.as_of.as_str())
}

/// The order of two stated as_of values: as instants, or as text when one does not parse.
fn later_as_of(a: &str, b: &str) -> std::cmp::Ordering {
    use chrono::DateTime;
    match (
        DateTime::parse_from_rfc3339(a),
        DateTime::parse_from_rfc3339(b),
    ) {
        (Ok(x), Ok(y)) => x.cmp(&y),
        _ => a.cmp(b),
    }
}

/// What the choice between two files of one source reads: the path and the stated as_of.
#[derive(Clone, Debug)]
pub struct CopyKey {
    pub path: PathBuf,
    stated_as_of: Option<String>,
}

impl CopyKey {
    pub fn of(path: PathBuf, item: &Item) -> CopyKey {
        let stated_as_of = stated_as_of(item).map(str::to_string);
        CopyKey { path, stated_as_of }
    }
}

/// File `a` is the source's file in place of file `b`: the newest stated as_of (a stated one
/// over none), then the newest mtime, then the first path in sorted order. A file whose mtime
/// cannot be read (it went away after the parse) is the older one: the import's own read of
/// that file reports it, and the scan of the other files goes on.
fn keeps_over(a: &CopyKey, b: &CopyKey) -> bool {
    use std::cmp::Ordering::{Equal, Greater};
    let by_as_of = match (&a.stated_as_of, &b.stated_as_of) {
        (Some(x), Some(y)) => later_as_of(x, y),
        (x, y) => x.is_some().cmp(&y.is_some()),
    };
    if by_as_of != Equal {
        return by_as_of == Greater;
    }
    let time = |f: &CopyKey| path_mtime(&f.path).ok();
    let by_mtime = match (time(a), time(b)) {
        (Some(x), Some(y)) => x.total_cmp(&y),
        (x, y) => x.is_some().cmp(&y.is_some()),
    };
    if by_mtime != Equal {
        return by_mtime == Greater;
    }
    a.path
        .to_string_lossy()
        .split('/')
        .lt(b.path.to_string_lossy().split('/'))
}

/// One file per source (repo and source), fed one file at a time: the file that `keeps_over`
/// every other file of its source, with a value the caller keeps for it. Sources stay in the
/// order of their first file. A caller that needs only a small value per file (doctor) holds
/// that value and not the parsed file.
pub struct OnePerSource<T>(IndexMap<(String, String), (CopyKey, T)>);

impl<T> Default for OnePerSource<T> {
    fn default() -> Self {
        OnePerSource(IndexMap::new())
    }
}

impl<T> OnePerSource<T> {
    /// Offer a file of the source; `value` runs only when the file takes the source's place.
    pub fn offer(&mut self, repo: String, source: String, key: CopyKey, value: impl FnOnce() -> T) {
        use indexmap::map::Entry;
        match self.0.entry((repo, source)) {
            Entry::Occupied(mut held) => {
                if keeps_over(&key, &held.get().0) {
                    held.insert((key, value()));
                }
            }
            Entry::Vacant(slot) => {
                slot.insert((key, value()));
            }
        }
    }

    /// The kept files: (repo, source), the file's key and its value.
    pub fn into_kept(self) -> impl Iterator<Item = ((String, String), CopyKey, T)> {
        self.0
            .into_iter()
            .map(|(source, (key, value))| (source, key, value))
    }
}

/// The files of one scan with their repos aliased, one file per source: see `OnePerSource`.
pub fn one_file_per_source(
    files: Vec<(PathBuf, Item)>,
    repo_aliases: &Aliases,
) -> Vec<(PathBuf, Item)> {
    let mut pick = OnePerSource::default();
    for (path, mut item) in files {
        if let Some(r) = repo_aliases.get(&item.repo) {
            item.repo = r.clone();
        }
        let key = CopyKey::of(path, &item);
        pick.offer(item.repo.clone(), item.source.clone(), key, || item);
    }
    pick.into_kept()
        .map(|(_, key, item)| (key.path, item))
        .collect()
}

/// Counts per `str(attr or "")`, most first, then by key.
pub fn count_by(items: &[Item], attr: &str) -> IndexMap<String, i64> {
    let mut counts: IndexMap<String, i64> = IndexMap::new();
    for it in items {
        let key = match attr {
            "repo" => &it.repo,
            "tag" => &it.tag,
            "kind" => &it.kind,
            _ => &it.source,
        };
        *counts.entry(key.clone()).or_default() += 1;
    }
    let mut pairs: Vec<(String, i64)> = counts.into_iter().collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    pairs.into_iter().collect()
}

/// The dict `run_import` returns, keys in Python's order (`skipped` repeats `deduped`).
#[derive(Clone, Debug, PartialEq)]
pub struct ImportResult {
    pub kind: String,
    pub total: i64,
    pub by_repo: IndexMap<String, i64>,
    pub by_tag: IndexMap<String, i64>,
    pub dry_run: bool,
    pub applied: bool,
    pub inserted: i64,
    pub deduped: i64,
    pub superseded: i64,
    pub supersede_missing: i64,
    pub rejected: i64,
    pub unresolved_supersedes: Vec<String>,
    pub failed_rows: Vec<String>,
    /// `<path>: <reason>` for each file of a folder the parser refused; nothing of it is stored.
    pub skipped: Vec<String>,
}

/// `run_import(source_kind, path, dry_run=..., apply=..., home=...)`.
pub fn run_import(
    source_kind: &str,
    path: &str,
    dry_run: bool,
    apply: bool,
    home: Option<&str>,
) -> Result<ImportResult, SmError> {
    let kind = source_kind.trim().to_lowercase();
    let mut rejected = 0i64;
    let cfg = load_config_value(home)?;
    let al = aliases_val(&cfg);
    let one_per_source = |files: Vec<(PathBuf, Item)>| -> Vec<Item> {
        one_file_per_source(files, &al)
            .into_iter()
            .map(|(_, item)| item)
            .collect()
    };
    let mut skipped = Vec::new();
    let mut scanned = |(files, refused): PathScan| {
        skipped = refused;
        one_per_source(files)
    };
    let items = match kind.as_str() {
        // Stream C boundary: sources::tasklog::load_tasklogs returns Scan (PyPath).
        "tasklog" => {
            let (files, refused) = load_tasklogs(path)?;
            let files = files.into_iter().map(|(p, it)| (p.to_os(), it)).collect();
            scanned((files, refused))
        }
        "handoff" => scanned(load_handoffs(path, Some(&repo_roots_val(&cfg)?))?),
        "proposal" => {
            let (items, n) = load_proposals_with_rejects(path)?;
            rejected = n as i64;
            alias_repos(items, &al)
        }
        _ => {
            return Err(SmError::value(format!(
                "Unknown import source: {}",
                quote_str(source_kind)
            )));
        }
    };
    let by_repo = count_by(&items, "repo");
    let by_tag = count_by(&items, "tag");
    let should_write = !dry_run && (kind != "proposal" || apply);
    let (mut inserted, mut deduped, mut superseded, mut supersede_missing) = (0, 0, 0, 0);
    let (mut unresolved, mut failed_rows) = (Vec::new(), Vec::new());
    if should_write {
        let conn = connect(&db_path_for(home)?.to_string_lossy(), None)?;
        (
            inserted,
            deduped,
            superseded,
            supersede_missing,
            unresolved,
            failed_rows,
        ) = put_items_batch(&conn, &items, kind == "proposal" && apply)?;
    }
    Ok(ImportResult {
        kind,
        total: items.len() as i64,
        by_repo,
        by_tag,
        dry_run: dry_run || !should_write,
        applied: should_write,
        inserted,
        deduped,
        superseded,
        supersede_missing,
        rejected,
        unresolved_supersedes: unresolved,
        failed_rows,
        skipped,
    })
}

// ---------------------------------------------------------------- auto-memory

/// The `AutomemoryPlan` dataclass. `sources` is a set: only membership and its size are used.
#[derive(Clone, Debug, PartialEq)]
pub struct AutomemoryPlan {
    pub root: PathBuf,
    pub sources: HashSet<String>,
    pub items: Vec<(MemoryFile, Item)>,
    pub unreadable: Vec<String>,
    pub unmapped: Vec<String>,
    pub yaml_errors: i64,
}

/// The repo of the session cwd, else of the
/// project folder name; never global or unassigned.
fn project_repo(
    project: &Path,
    repo_aliases: &Aliases,
    roots: &[String],
) -> Result<Option<String>, SmError> {
    // Stream C boundary: sources::automemory::transcript_cwd takes &PyPath.
    let proj_py = PyPath::new(&project.to_string_lossy());
    if let Some(cwd) = transcript_cwd(&proj_py)?.filter(|c| !c.is_empty()) {
        let repo = resolve_repo(Some(&cwd), repo_aliases, roots)?;
        if repo != "unassigned" && repo != "global" {
            return Ok(Some(repo));
        }
    }
    let repo = project_dir_repo(file_name_str(project), repo_aliases, roots)?;
    Ok((repo != "unassigned" && repo != "global").then_some(repo))
}

/// `plan_automemory(root, repo_aliases, roots)`.
pub fn plan_automemory(
    root: &Path,
    repo_aliases: &Aliases,
    roots: &[String],
) -> Result<AutomemoryPlan, SmError> {
    let mut plan = AutomemoryPlan {
        root: root.to_path_buf(),
        sources: HashSet::new(),
        items: Vec::new(),
        unreadable: Vec::new(),
        unmapped: Vec::new(),
        yaml_errors: 0,
    };
    let mut repos: HashMap<String, Option<String>> = HashMap::new();
    // Stream C boundary: sources::automemory::{discover, parse_memory_file} take PyPath.
    let root_py = PyPath::new(&root.to_string_lossy());
    for path in discover(&root_py)? {
        let project = path.parent().parent();
        plan.sources
            .insert(format!("{SOURCE_PREFIX}{}/{}", project.name(), path.name()));
        // reading, parsing or converting one note raises for that note alone
        let Ok(mf) = parse_memory_file(&path) else {
            plan.unreadable.push(path.as_str().to_string());
            continue;
        };
        if !repos.contains_key(project.as_str()) {
            let r = project_repo(&project.to_os(), repo_aliases, roots)?;
            repos.insert(project.as_str().to_string(), r);
        }
        let Some(repo) = repos[project.as_str()].clone() else {
            plan.unmapped.push(path.as_str().to_string());
            continue;
        };
        plan.yaml_errors += i64::from(mf.yaml_error);
        let item = to_item(&mf, &repo);
        plan.items.push((mf, item));
    }
    Ok(plan)
}

/// `automemory_without_file(conn, plan)`: active auto-memory items whose file is gone, as
/// (id, source, its memory folder still exists).
pub fn automemory_without_file(
    conn: &Connection,
    plan: &AutomemoryPlan,
) -> Result<Vec<(String, String, bool)>, SmError> {
    let mut stmt = conn.prepare(
        "SELECT id, source FROM items WHERE status = 'active' AND source LIKE ? ORDER BY rowid",
    )?;
    let rows = stmt
        .query_map([format!("{SOURCE_PREFIX}%")], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let prefix_len = SOURCE_PREFIX.chars().count() as isize;
    // the store holds each source in its redacted form
    let stored: HashSet<String> = plan
        .sources
        .iter()
        .map(|s| redact_text(s, None, None))
        .collect();
    let mut gone = Vec::new();
    for (id, source) in rows {
        if stored.contains(&source) {
            continue;
        }
        let rest = char_slice(&source, Some(prefix_len), None);
        let project_dir = rest.split_once('/').map_or(rest, |(a, _)| a);
        let exists = plan.root.join(project_dir).join("memory").is_dir();
        gone.push((id, source, exists));
    }
    Ok(gone)
}

/// The dict `run_automemory_import` returns, keys in Python's order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AutomemoryResult {
    pub added: i64,
    pub updated: i64,
    pub retired: i64,
    pub unchanged: i64,
    pub files: i64,
    pub unreadable: Vec<String>,
    pub unmapped: Vec<String>,
    pub yaml_errors: i64,
    pub dry_run: bool,
}

/// `run_automemory_import(root=..., dry_run=..., home=...)`: sync every auto-memory file to one
/// item; a dry run does the same work and rolls it back.
pub fn run_automemory_import(
    root: Option<&str>,
    dry_run: bool,
    home: Option<&str>,
) -> Result<AutomemoryResult, SmError> {
    let cfg = load_config_value(home)?;
    let am_root = match root {
        Some(r) => expand_tilde(r)?,
        None => {
            let raw = path_of_val(cfg2_val(&cfg, "automemory", "root")?)?;
            expand_tilde(&raw.to_string_lossy())?
        }
    };
    let plan = plan_automemory(&am_root, &aliases_val(&cfg), &roots_of_val(&cfg)?)?;
    let mut res = AutomemoryResult::default();
    let conn = connect(&db_path_for(home)?.to_string_lossy(), None)?;
    if dry_run {
        execute_waiting_for_lock(&conn, "BEGIN IMMEDIATE", None)?;
    }
    // retire first: a renamed file then inserts under its new source instead of deduping
    for (item_id, _source, folder_exists) in automemory_without_file(&conn, &plan)? {
        if folder_exists {
            res.retired += retire_item(&conn, &item_id)?;
        }
    }
    (res.added, res.updated, res.unchanged) = sync_source_items(
        &conn,
        SOURCE_PREFIX,
        plan.items.iter().map(|(_, item)| item),
    )?;
    if dry_run {
        conn.execute_batch("ROLLBACK")?;
    }
    drop(conn);
    res.files = plan.sources.len() as i64;
    res.unreadable = plan.unreadable;
    res.unmapped = plan.unmapped;
    res.yaml_errors = plan.yaml_errors;
    res.dry_run = dry_run;
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn it(repo: &str, tag: &str) -> Item {
        Item::new("x", repo, "fact", "t", "b", tag)
    }

    #[test]
    fn count_by_orders_most_first_then_by_key() {
        let items = vec![it("b", "t1"), it("a", "t1"), it("b", "t2"), it("c", "t1")];
        let got: Vec<(String, i64)> = count_by(&items, "repo").into_iter().collect();
        assert_eq!(got, vec![("b".into(), 2), ("a".into(), 1), ("c".into(), 1)]);
        assert!(count_by(&[], "tag").is_empty());
    }

    #[test]
    fn alias_repos_renames_only_listed_repos() {
        let mut al = Aliases::new();
        al.insert("a-wt".into(), "a".into());
        let got: Vec<String> = alias_repos(vec![it("a-wt", "x"), it("b", "x")], &al)
            .into_iter()
            .map(|i| i.repo)
            .collect();
        assert_eq!(got, vec!["a", "b"]);
    }

    #[test]
    fn config_value_conversions_follow_python() {
        assert_eq!(
            float_of_val(&toml::Value::String(" 2.5 ".into())).unwrap(),
            2.5
        );
        assert_eq!(float_of_val(&toml::Value::Boolean(true)).unwrap(), 1.0);
        assert_eq!(
            float_of_val(&toml::Value::Array(vec![]))
                .unwrap_err()
                .python_text(),
            "TypeError: float() argument must be a string or a real number, not 'list'"
        );
        assert_eq!(
            float_of_val(&toml::Value::String("x".into()))
                .unwrap_err()
                .python_text(),
            "ValueError: could not convert string to float: 'x'"
        );
        assert_eq!(int_of_val(&toml::Value::Float(7.9)).unwrap(), 7);
        assert_eq!(
            path_of_val(&toml::Value::Integer(3)).unwrap_err().class,
            "TypeError"
        );
    }

    /// One git repo `gh/alpha`, its project folder with one memory file `a.md` and a config
    /// whose `[automemory] root` is that projects folder: (tempdir, home, memory folder).
    fn automemory_fixture() -> (tempfile::TempDir, String, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path();
        let repo = t.join("gh/alpha");
        std::fs::create_dir_all(&repo).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .arg(&repo)
                .status()
                .unwrap()
                .success()
        );
        let mem = t.join("projects/p-alpha/memory");
        std::fs::create_dir_all(&mem).unwrap();
        std::fs::write(
            t.join("projects/p-alpha/s1.jsonl"),
            format!("{{\"cwd\": \"{}\"}}\n", repo.display()),
        )
        .unwrap();
        std::fs::write(
            mem.join("a.md"),
            "---\nname: a\ndescription: a\nmetadata:\n  type: project\n  tag: decided\n  modified: 2026-10-02T01:00:00Z\n---\nBody A\n",
        )
        .unwrap();
        let home = t.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[automemory]\nroot = \"{}\"\n[upkeep]\ntasklog_roots = []\nhandoff_dirs = []\n",
                t.join("projects").display()
            ),
        )
        .unwrap();
        (tmp, home.to_str().unwrap().to_string(), mem)
    }

    fn am_counts(r: &AutomemoryResult) -> (i64, i64, i64, i64) {
        (r.added, r.updated, r.retired, r.unchanged)
    }

    #[test]
    fn automemory_dry_run_writes_nothing() {
        let (_tmp, home, _mem) = automemory_fixture();
        let h = home.as_str();
        let r = run_automemory_import(None, true, Some(h)).unwrap();
        assert_eq!((r.added, r.updated, r.retired, r.unchanged), (1, 0, 0, 0));
        let conn = connect(&db_path_for(Some(h)).unwrap().to_string_lossy(), None).unwrap();
        let n: i64 = conn
            .query_row(
                "SELECT count(*) FROM items WHERE source LIKE 'automemory:%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0);
        let r = run_automemory_import(None, false, Some(h)).unwrap();
        assert_eq!((r.added, r.updated, r.retired, r.unchanged), (1, 0, 0, 0));
    }

    /// Another process holds the write lock: a run over unchanged files still finishes, because
    /// an unchanged file needs no write.
    #[test]
    fn automemory_unchanged_file_needs_no_write_lock() {
        let (_tmp, home, _mem) = automemory_fixture();
        let h = home.as_str();
        let r = run_automemory_import(None, false, Some(h)).unwrap();
        assert_eq!(am_counts(&r), (1, 0, 0, 0));
        let holder = rusqlite::Connection::open(db_path_for(Some(h)).unwrap()).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        let r = run_automemory_import(None, false, Some(h)).unwrap();
        assert_eq!(am_counts(&r), (0, 0, 0, 1));
        holder.execute_batch("ROLLBACK").unwrap();
    }

    /// A file whose body the store redacts is compared in its stored (redacted) form, so it is
    /// unchanged too and needs no write lock.
    #[test]
    fn automemory_unchanged_redacted_file_needs_no_write_lock() {
        let (_tmp, home, mem) = automemory_fixture();
        let h = home.as_str();
        std::fs::write(
            mem.join("b.md"),
            "---\nname: b\ndescription: b\nmetadata:\n  type: project\n  tag: decided\n---\nSet password=Zx9Qw8Er7Ty6 here\n",
        )
        .unwrap();
        let r = run_automemory_import(None, false, Some(h)).unwrap();
        assert_eq!(am_counts(&r), (2, 0, 0, 0));
        let db = db_path_for(Some(h)).unwrap();
        let holder = rusqlite::Connection::open(&db).unwrap();
        let body: String = holder
            .query_row(
                "SELECT body FROM items WHERE source = 'automemory:p-alpha/b.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(body, "Set [REDACTED:key_value] here");
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        let r = run_automemory_import(None, false, Some(h)).unwrap();
        assert_eq!(am_counts(&r), (0, 0, 0, 2));
        holder.execute_batch("ROLLBACK").unwrap();
    }

    /// A file name the store redacts in the source still matches its file on the next run, so
    /// the item is neither retired nor added again.
    #[test]
    fn automemory_redacted_source_still_matches_its_file() {
        let (_tmp, home, mem) = automemory_fixture();
        let h = home.as_str();
        std::fs::write(
            mem.join("token=Zx9Qw8Er7Ty6.md"),
            "---\nname: b\ndescription: b\nmetadata:\n  type: project\n  tag: decided\n---\nBody B\n",
        )
        .unwrap();
        let r = run_automemory_import(None, false, Some(h)).unwrap();
        assert_eq!((am_counts(&r), r.files), ((2, 0, 0, 0), 2));
        let db = db_path_for(Some(h)).unwrap();
        let conn = rusqlite::Connection::open(&db).unwrap();
        let source: String = conn
            .query_row("SELECT source FROM items WHERE body = 'Body B'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(source, "automemory:p-alpha/[REDACTED:key_value]");
        let r = run_automemory_import(None, false, Some(h)).unwrap();
        assert_eq!(am_counts(&r), (0, 0, 0, 2));
    }

    /// An edit with the same size and mtime updates the item, a retired item of an unchanged
    /// file comes back, and a deleted file retires its item.
    #[test]
    fn automemory_edit_retire_and_delete_still_sync() {
        let (_tmp, home, mem) = automemory_fixture();
        let h = home.as_str();
        let a = mem.join("a.md");
        assert_eq!(
            am_counts(&run_automemory_import(None, false, Some(h)).unwrap()),
            (1, 0, 0, 0)
        );
        let mtime = std::fs::metadata(&a).unwrap().modified().unwrap();
        let text = std::fs::read_to_string(&a)
            .unwrap()
            .replace("Body A", "Body B");
        std::fs::write(&a, text).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&a)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(
            am_counts(&run_automemory_import(None, false, Some(h)).unwrap()),
            (0, 1, 0, 0)
        );
        let conn = connect(&db_path_for(Some(h)).unwrap().to_string_lossy(), None).unwrap();
        let active = |conn: &Connection| -> Vec<(String, String)> {
            let mut st = conn
                .prepare("SELECT body, status FROM items WHERE source = 'automemory:p-alpha/a.md' ORDER BY rowid")
                .unwrap();
            st.query_map([], |r| Ok((r.get(0).unwrap(), r.get(1).unwrap())))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        assert_eq!(
            active(&conn),
            vec![
                ("Body A".to_string(), "superseded".to_string()),
                ("Body B".to_string(), "active".to_string())
            ]
        );
        conn.execute(
            "UPDATE items SET status = 'superseded', superseded_by = NULL WHERE status = 'active'",
            [],
        )
        .unwrap();
        assert_eq!(
            am_counts(&run_automemory_import(None, false, Some(h)).unwrap()),
            (1, 0, 0, 0)
        );
        assert_eq!(active(&conn).len(), 3);
        assert_eq!(
            active(&conn)[2],
            ("Body B".to_string(), "active".to_string())
        );
        std::fs::remove_file(&a).unwrap();
        assert_eq!(
            am_counts(&run_automemory_import(None, false, Some(h)).unwrap()),
            (0, 0, 1, 0)
        );
        assert_eq!(
            active(&conn)[2],
            ("Body B".to_string(), "superseded".to_string())
        );
    }

    fn file(path: &str, repo: &str, source: &str, as_of: &str) -> (PathBuf, Item) {
        let mut item = it(repo, "derived");
        item.source = source.into();
        item.as_of = as_of.into();
        (PathBuf::from(path), item)
    }

    fn kept(files: &[(PathBuf, Item)]) -> Vec<(&str, &str)> {
        files
            .iter()
            .map(|(p, i)| (p.to_str().unwrap(), i.repo.as_str()))
            .collect()
    }

    /// Files of other sources all stay, in their order; an alias makes two repos one source,
    /// and the later stated as_of is kept, at the place of the first copy.
    #[test]
    fn one_file_per_source_keeps_other_sources_and_joins_aliased_repos() {
        let mut al = Aliases::new();
        al.insert("a-wt".into(), "a".into());
        let at = |h: u32| format!("2026-11-01T{h:02}:00:00+00:00");
        let files = vec![
            file("/x/1", "a", "task:t1", &at(9)),
            file("/x/2", "b", "task:t1", &at(9)),
            file("/x/3", "a", "handoff:t1", &at(9)),
            file("/x/4", "a-wt", "task:t1", &at(10)),
        ];
        let got = one_file_per_source(files, &al);
        assert_eq!(kept(&got), [("/x/4", "a"), ("/x/2", "b"), ("/x/3", "a")]);
        assert!(one_file_per_source(Vec::new(), &al).is_empty());
    }

    /// One stated as_of sends the choice to the file times. A copy whose file time cannot be
    /// read loses the tie, so a copy that is gone never stops the scan; two such copies fall
    /// to the path order.
    #[test]
    fn one_file_per_source_reads_file_times_only_on_a_tie() {
        let as_of = "2026-11-01T09:00:00+00:00";
        let files = vec![
            file("/nowhere/1", "a", "task:t1", as_of),
            file("/nowhere/2", "a", "task:t1", "2026-11-01T08:00:00+00:00"),
        ];
        let got = one_file_per_source(files, &Aliases::new());
        assert_eq!(kept(&got), [("/nowhere/1", "a")]);
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("z.yaml");
        std::fs::write(&real, "id: t1\n").unwrap();
        let real = real.to_str().unwrap();
        let gone = file("/nowhere/1", "a", "task:t1", as_of);
        let here = file(real, "a", "task:t1", as_of);
        for tie in [vec![gone.clone(), here.clone()], vec![here, gone]] {
            let got = one_file_per_source(tie, &Aliases::new());
            assert_eq!(kept(&got), [(real, "a")]);
        }
        let both_gone = vec![
            file("/nowhere/2", "a", "task:t1", as_of),
            file("/nowhere/1", "a", "task:t1", as_of),
        ];
        let got = one_file_per_source(both_gone, &Aliases::new());
        assert_eq!(kept(&got), [("/nowhere/1", "a")]);
    }

    /// Two stated as_of values are compared as instants. In a zone with daylight saving time
    /// the parser gives 05:30 UTC and 06:10 UTC on the night clocks go back as `01:30-04:00`
    /// and `01:10-05:00`: the later time is the earlier text.
    #[test]
    fn one_file_per_source_compares_stated_as_of_as_instants() {
        let files = vec![
            file("/nowhere/1", "a", "task:t1", "2026-11-01T01:30:00-04:00"),
            file("/nowhere/2", "a", "task:t1", "2026-11-01T01:10:00-05:00"),
        ];
        let got = one_file_per_source(files, &Aliases::new());
        assert_eq!(kept(&got), [("/nowhere/2", "a")]);
    }

    #[test]
    fn unknown_source_kind_is_a_value_error() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_str().unwrap();
        let e = run_import("nope", "/x", false, false, Some(home)).unwrap_err();
        assert_eq!(e.python_text(), "ValueError: Unknown import source: 'nope'");
    }
}
