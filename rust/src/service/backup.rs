use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use regex::Regex;
use rusqlite::Connection;
use rusqlite::backup::{Backup, StepResult};

use crate::clock;
use crate::config::{db_path_for, home_dir_for};
use crate::core::path::{ensure_dir, file_name_str, path_mtime, sorted_pathbufs};
use crate::error::{Base, SmError};

/// The reply of `run_backup`: `{"path", "quick_check", "items", "deleted"}` in that order.
#[derive(Clone, Debug, PartialEq)]
pub struct BackupResult {
    pub path: String,
    pub quick_check: String,
    pub items: i64,
    pub deleted: Vec<String>,
}

static AUTO_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^memory-\d{8}-\d{6}-auto\.db\n?\z").expect("auto backup regex"));

/// `AUTO_RE.match(name)` for `^memory-\d{8}-\d{6}-auto\.db$`: `\d` is any Unicode decimal digit,
/// and `$` also matches before one final `\n`.
fn auto_re_match(name: &str) -> bool {
    AUTO_RE.is_match(name)
}

/// `auto_backups(home)`: the `*-auto.db` copies, oldest first (the name holds the time); no
/// other file counts. Sorted by path components.
pub fn auto_backups(home: Option<&str>) -> Result<Vec<PathBuf>, SmError> {
    let bdir = home_dir_for(home)?.join("backups");
    if !bdir.is_dir() {
        return Ok(Vec::new());
    }
    let mut found: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(&bdir).map_err(|e| SmError::from_io(&e, Some(&bdir)))? {
        let entry = entry.map_err(|e| SmError::from_io(&e, Some(&bdir)))?;
        let p = entry.path();
        if p.is_file() && auto_re_match(file_name_str(&p)) {
            found.push(p);
        }
    }
    Ok(sorted_pathbufs(found))
}

/// `backup_age_hours(home)`: hours since the newest auto copy was written, or None.
pub fn backup_age_hours(home: Option<&str>) -> Result<Option<f64>, SmError> {
    let found = auto_backups(home)?;
    let Some(newest) = found.last() else {
        return Ok(None);
    };
    Ok(Some((clock::now_epoch() - path_mtime(newest)?) / 3600.0))
}

fn open(path: &Path) -> Result<Connection, SmError> {
    Connection::open(path).map_err(|e| SmError::sqlite_open(&e, path))
}

/// The backup, the check and the count, on two open connections (the `try` body).
fn copy_and_check(src: &Connection, out: &mut Connection) -> Result<(String, i64), SmError> {
    // `src.backup(out)`: pages=-1 copies every page in one step; on BUSY or LOCKED Python
    // sleeps 250 ms and steps again (Modules/_sqlite/connection.c `backup_impl`).
    {
        let b = Backup::new(src, out).map_err(|e| SmError::sqlite(&e))?;
        loop {
            match b.step(-1).map_err(|e| SmError::sqlite(&e))? {
                StepResult::Done => break,
                StepResult::More => {}
                _ => std::thread::sleep(Duration::from_millis(250)),
            }
        }
    }
    let check: String = out
        .query_row("PRAGMA quick_check", [], |r| r.get(0))
        .map_err(|e| SmError::sqlite(&e))?;
    let items: i64 = out
        .query_row("SELECT count(*) FROM items", [], |r| r.get(0))
        .map_err(|e| SmError::sqlite(&e))?;
    Ok((check, items))
}

/// Native backup entry point taking `keep` (`None` keeps every copy, i.e. huge positive keep).
pub fn run_backup_keep(keep: Option<usize>, home: Option<&str>) -> Result<BackupResult, SmError> {
    if keep == Some(0) {
        return Err(SmError::value("--keep must be at least 1, got 0"));
    }
    let db = db_path_for(home)?;
    if !db.is_file() {
        return Err(SmError::new(
            Base::Os,
            "FileNotFoundError",
            format!("memory.db not found: {}", db.display()),
        ));
    }
    let bdir = home_dir_for(home)?.join("backups");
    ensure_dir(&bdir)?;
    let stamp = clock::now_local().format("%Y%m%d-%H%M%S");
    let dest = bdir.join(format!("memory-{stamp}-auto.db"));
    // The copy takes a name `auto_backups` matches only once it passes its check: a failed copy
    // must never be the backup doctor tells the user to restore, nor replace a copy of this second.
    // The part name is this run's own, so two runs in one second never write one file; the
    // rename then puts a checked copy under the second's name, over any copy kept there before.
    static RUNS: AtomicU64 = AtomicU64::new(0);
    let run = RUNS.fetch_add(1, Ordering::Relaxed);
    let part = bdir.join(format!(
        "memory-{stamp}-auto.db.{}-{run}.part",
        std::process::id()
    ));
    let res = open(&db).and_then(|src| {
        let mut out = open(&part)?;
        copy_and_check(&src, &mut out)
    });
    let res = res.and_then(|(check, items)| match check.as_str() {
        "ok" => Ok((check, items)),
        _ => Err(SmError::runtime(format!(
            "the backup copy of {} does not pass quick_check: {check}",
            db.display()
        ))),
    });
    let res = res.and_then(|r| {
        std::fs::rename(&part, &dest).map_err(|e| SmError::from_io(&e, Some(&dest)))?;
        Ok(r)
    });
    let (check, items) = match res {
        Ok(r) => r,
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
    };
    let found = auto_backups(home)?;
    let cut = match keep {
        Some(k) => found.len().saturating_sub(k),
        None => 0,
    };
    let mut deleted = Vec::new();
    for old in &found[..cut] {
        // A run of the same second may have deleted it first.
        match std::fs::remove_file(old) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(SmError::from_io(&e, Some(old)));
            }
            _ => deleted.push(old.to_string_lossy().into_owned()),
        }
    }
    Ok(BackupResult {
        path: dest.to_string_lossy().into_owned(),
        quick_check: check,
        items,
        deleted,
    })
}

/// `run_backup(keep=..., home=...)`: `keep` is the integer text of `--keep` or `[backup] keep`; a
/// count past i64 keeps every copy.
pub fn run_backup(keep: &str, home: Option<&str>) -> Result<BackupResult, SmError> {
    let too_few =
        |k: &dyn std::fmt::Display| SmError::value(format!("--keep must be at least 1, got {k}"));
    let keep_usize = match keep.parse::<i64>() {
        Ok(k) if k < 1 => return Err(too_few(&k)),
        Ok(k) => Some(usize::try_from(k).unwrap_or(usize::MAX)),
        Err(_) if keep.starts_with('-') => return Err(too_few(&keep)),
        Err(_) => None,
    };
    run_backup_keep(keep_usize, home)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> (tempfile::TempDir, String) {
        let t = tempfile::tempdir().expect("a temp dir");
        let h = t.path().to_str().expect("a utf-8 temp path").to_string();
        (t, h)
    }

    fn store(home: &str, sql: &str) {
        let c = Connection::open(format!("{home}/memory.db")).expect("open");
        c.execute_batch(sql).expect("seed sql");
    }

    fn names(home: &str) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(format!("{home}/backups"))
            .expect("backups")
            .map(|e| e.expect("entry").file_name().into_string().expect("utf-8"))
            .collect();
        v.sort();
        v
    }

    /// Runs of `run_backup_keep(Some(1))` started together in `threads` threads over 200 old
    /// copies, until `want` rounds land all in one second; each such round must pass every run and
    /// leave one copy, under that second's name.
    fn same_second_rounds(threads: usize, want: usize) {
        let (_t, h) = home();
        store(
            &h,
            "CREATE TABLE items(title); INSERT INTO items VALUES ('seed item');",
        );
        let bdir = format!("{h}/backups");
        std::fs::create_dir(&bdir).unwrap();
        let mut same = 0;
        for _ in 0..40 {
            for i in 0..200 {
                let old = format!(
                    "memory-2019{:02}{:02}-000000-auto.db",
                    i / 28 + 1,
                    i % 28 + 1
                );
                std::fs::write(format!("{bdir}/{old}"), b"").unwrap();
            }
            let gate = std::sync::Arc::new(std::sync::Barrier::new(threads));
            let runs: Vec<_> = (0..threads)
                .map(|_| {
                    let (gate, h) = (gate.clone(), h.clone());
                    std::thread::spawn(move || {
                        gate.wait();
                        run_backup_keep(Some(1), Some(&h))
                    })
                })
                .collect();
            let results: Vec<_> = runs.into_iter().map(|r| r.join().unwrap()).collect();
            let paths: Vec<String> = results
                .iter()
                .map(|r| match r {
                    Ok(b) => b.path.clone(),
                    Err(e) => panic!("a run of the same round failed: {e}"),
                })
                .collect();
            if paths.iter().any(|p| *p != paths[0]) {
                continue;
            }
            assert!(
                results
                    .iter()
                    .all(|r| r.as_ref().unwrap().quick_check == "ok")
            );
            let name = Path::new(&paths[0]).file_name().unwrap().to_str().unwrap();
            assert_eq!(names(&h), [name]);
            same += 1;
            if same == want {
                return;
            }
        }
        panic!("only {same} of 40 rounds landed in one second");
    }

    #[test]
    fn runs_in_one_second_all_pass_and_leave_one_copy() {
        // The part name is the run's own and a copy another run deleted first is no error.
        same_second_rounds(4, 5);
    }

    #[test]
    fn copies_checks_and_keeps_the_newest_auto_copies() {
        let (_t, h) = home();
        store(
            &h,
            "CREATE TABLE items(title); INSERT INTO items VALUES ('seed item');",
        );
        let bdir = format!("{h}/backups");
        std::fs::create_dir(&bdir).unwrap();
        let olds: Vec<String> = (1..8)
            .map(|d| format!("memory-2026010{d}-000000-auto.db"))
            .collect();
        let others = [
            "memory-20260101-000000-pre-refs.db",
            "memory-20260101-000000-auto.db-wal",
            "config-x.toml",
        ];
        for n in olds.iter().map(String::as_str).chain(others) {
            std::fs::write(format!("{bdir}/{n}"), b"").unwrap();
        }
        let res = run_backup("7", Some(&h)).unwrap();
        assert_eq!((res.quick_check.as_str(), res.items), ("ok", 1));
        assert_eq!(
            res.deleted,
            vec![format!("{bdir}/memory-20260101-000000-auto.db")]
        );
        let new_name = res.path.rsplit('/').next().unwrap().to_string();
        let mut want: Vec<String> = olds[1..].to_vec();
        want.extend([new_name.clone()]);
        want.extend(others.iter().map(|s| s.to_string()));
        want.sort();
        assert_eq!(names(&h), want);
        assert!(auto_re_match(&new_name), "{new_name}");
        let copy = Connection::open(&res.path).unwrap();
        let title: String = copy
            .query_row("SELECT title FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(title, "seed item");
    }

    #[test]
    fn refuses_keep_below_one_and_a_missing_store() {
        let (_t, h) = home();
        let e = run_backup("0", Some(&h)).unwrap_err();
        assert_eq!(
            e.python_text(),
            "ValueError: --keep must be at least 1, got 0"
        );
        let big = format!("-{}", "9".repeat(25));
        let e = run_backup(&big, Some(&h)).unwrap_err();
        assert_eq!(
            e.msg,
            format!("--keep must be at least 1, got -{}", "9".repeat(25))
        );
        let e = run_backup("7", Some(&h)).unwrap_err();
        assert_eq!(
            e.python_text(),
            format!("FileNotFoundError: memory.db not found: {h}/memory.db")
        );
        assert!(e.is(Base::Os));
        assert!(!std::path::Path::new(&format!("{h}/backups")).exists());
    }

    #[test]
    fn a_huge_keep_deletes_nothing_and_keep_one_leaves_only_the_newest() {
        let (_t, h) = home();
        store(&h, "CREATE TABLE items(title);");
        std::fs::create_dir(format!("{h}/backups")).unwrap();
        std::fs::write(format!("{h}/backups/memory-20200101-000000-auto.db"), b"").unwrap();
        let first = run_backup(&"9".repeat(25), Some(&h)).unwrap();
        assert_eq!((first.items, first.deleted.len()), (0, 0));
        let res = run_backup("1", Some(&h)).unwrap();
        // The name stamps whole seconds: two calls in one second share it and the second
        // overwrites the first; across a second boundary the first is one more old copy.
        let mut old = vec![format!("{h}/backups/memory-20200101-000000-auto.db")];
        if first.path != res.path {
            old.push(first.path);
        }
        assert_eq!(res.deleted, old);
        assert_eq!(
            names(&h),
            [res.path.rsplit('/').next().unwrap().to_string()]
        );
    }

    /// A store whose index root page holds no cells: the copy runs and counts, and only
    /// `quick_check` finds the rows missing from the index.
    fn index_without_rows(h: &str) {
        store(
            h,
            "PRAGMA page_size=1024; CREATE TABLE items(title); INSERT INTO items VALUES ('a');
             CREATE TABLE t(x); CREATE INDEX tx ON t(x);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<200) INSERT INTO t SELECT i FROM n;",
        );
        let root: i64 = Connection::open(format!("{h}/memory.db"))
            .unwrap()
            .query_row(
                "SELECT rootpage FROM sqlite_master WHERE name='tx'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let path = format!("{h}/memory.db");
        let mut bytes = std::fs::read(&path).unwrap();
        let at = (root as usize - 1) * 1024;
        // Page header: interior or leaf index page; drop its cell count to 0 so the index holds no rows.
        bytes[at + 3] = 0;
        bytes[at + 4] = 0;
        std::fs::write(&path, bytes).unwrap();
    }

    #[test]
    fn a_copy_that_fails_quick_check_is_a_runtime_error() {
        let (_t, h) = home();
        index_without_rows(&h);
        let e = run_backup("7", Some(&h)).unwrap_err();
        assert_eq!(e.python_name(), "RuntimeError");
        let prefix = format!("the backup copy of {h}/memory.db does not pass quick_check: ");
        assert!(e.msg.starts_with(&prefix), "{}", e.msg);
        assert!(!e.msg.ends_with(": ok"), "{}", e.msg);
    }

    /// With keep = 1 a passing copy would rotate the older ones out; a failing copy leaves the
    /// folder as it was. The copies named for this second and the next stand for a good backup
    /// made in the same second as the failing one, which shares its name.
    #[test]
    fn a_copy_that_fails_quick_check_leaves_no_file_and_deletes_no_copy() {
        let (_t, h) = home();
        index_without_rows(&h);
        std::fs::create_dir(format!("{h}/backups")).unwrap();
        let now = clock::now_local();
        let mut olds: Vec<String> = [
            now - chrono::Duration::days(1),
            now,
            now + chrono::Duration::seconds(1),
        ]
        .iter()
        .map(|t| format!("memory-{}-auto.db", t.format("%Y%m%d-%H%M%S")))
        .collect();
        olds.sort();
        for n in &olds {
            std::fs::write(format!("{h}/backups/{n}"), b"older copy").unwrap();
        }
        run_backup("1", Some(&h)).unwrap_err();
        assert_eq!(names(&h), olds);
        for n in &olds {
            assert_eq!(
                std::fs::read(format!("{h}/backups/{n}")).unwrap(),
                b"older copy"
            );
        }
    }

    #[test]
    fn auto_backups_match_unicode_digits_and_a_final_newline_and_sort_by_name() {
        let (_t, h) = home();
        let bdir = format!("{h}/backups");
        std::fs::create_dir(&bdir).unwrap();
        for n in [
            "memory-20260102-000000-auto.db",
            "memory-\u{0662}0260101-000000-auto.db",
            "memory-20260101-000000-auto.db\n",
            "memory-20260101-000000-auto.dbx",
            "memory-2026010-0000000-auto.db",
            "memory-202601010000000-auto.db",
            "memory-2026010a-000000-auto.db",
            "memory-20260101-0000000-auto.db",
            "20260101-000000-auto.db",
            "memory-20260101-000000",
            "notes.txt",
        ] {
            std::fs::write(format!("{bdir}/{n}"), b"").unwrap();
        }
        std::fs::create_dir(format!("{bdir}/memory-20260103-000000-auto.db")).unwrap();
        std::os::unix::fs::symlink("missing", format!("{bdir}/memory-20260104-000000-auto.db"))
            .unwrap();
        std::os::unix::fs::symlink(
            "notes.txt",
            format!("{bdir}/memory-20260105-000000-auto.db"),
        )
        .unwrap();
        let got: Vec<String> = auto_backups(Some(&h))
            .unwrap()
            .iter()
            .map(|p| file_name_str(p).to_string())
            .collect();
        assert_eq!(
            got,
            [
                "memory-20260101-000000-auto.db\n",
                "memory-20260102-000000-auto.db",
                "memory-20260105-000000-auto.db",
                "memory-\u{0662}0260101-000000-auto.db",
            ]
        );
    }

    #[test]
    fn backup_age_is_none_without_copies_or_with_only_other_files() {
        let (_t, h) = home();
        assert_eq!(backup_age_hours(Some(&h)).unwrap(), None);
        std::fs::create_dir(format!("{h}/backups")).unwrap();
        std::fs::write(format!("{h}/backups/notes.txt"), b"").unwrap();
        assert_eq!(backup_age_hours(Some(&h)).unwrap(), None);
    }

    /// The age counts from the newest copy by name, whose mtime is `whole - 7200.25` s (a quarter
    /// second kept): `sources::mtime` returns it to the bit, and the age is the time since it. Without the nanoseconds the age is 0.25 s too
    /// long, which falls outside the window between the two clock reads.
    #[test]
    fn backup_age_keeps_the_sub_second_part_of_the_mtime() {
        let (_t, h) = home();
        std::fs::create_dir(format!("{h}/backups")).unwrap();
        let p = format!("{h}/backups/memory-20260101-000000-auto.db");
        std::fs::write(&p, b"").unwrap();
        // Newest by name wins, though this copy was written later.
        std::fs::write(format!("{h}/backups/memory-20250101-000000-auto.db"), b"").unwrap();
        let mtime = clock::now_epoch().floor() - 7200.0 + 0.25;
        let when = std::time::UNIX_EPOCH + Duration::from_secs_f64(mtime);
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(when)
            .unwrap();
        assert_eq!(path_mtime(Path::new(&p)).unwrap(), mtime);
        let before = clock::now_epoch();
        let age_h = backup_age_hours(Some(&h)).unwrap().unwrap();
        let after = clock::now_epoch();
        let age_s = age_h * 3600.0;
        assert!(
            before - mtime - 1e-3 <= age_s && age_s <= after - mtime + 1e-3,
            "{age_s} not in [{}, {}]",
            before - mtime,
            after - mtime
        );
    }

    /// The source is write-locked by another connection, so the first backup step answers BUSY
    /// (the source has no busy timeout). The copy must wait 250 ms and step again until the
    /// writer commits, and then holds the writer's row. The writer commits only after the
    /// source's busy handler ran, so the lock outlasts the first step whatever the machine load.
    #[test]
    fn a_locked_source_is_retried_until_the_writer_commits() {
        use std::sync::{Mutex, mpsc};
        static BUSY: Mutex<Option<mpsc::Sender<()>>> = Mutex::new(None);
        fn on_busy(_tries: i32) -> bool {
            if let Some(tx) = BUSY.lock().unwrap().as_ref() {
                tx.send(()).unwrap();
            }
            false
        }
        let (_t, h) = home();
        store(
            &h,
            "CREATE TABLE items(title); INSERT INTO items VALUES ('seed');",
        );
        let path = format!("{h}/memory.db");
        let (locked_tx, locked_rx) = mpsc::channel();
        let (busy_tx, busy_rx) = mpsc::channel();
        *BUSY.lock().unwrap() = Some(busy_tx);
        let writer = std::thread::spawn({
            let path = path.clone();
            move || {
                let w = Connection::open(&path).unwrap();
                w.execute_batch("BEGIN EXCLUSIVE; INSERT INTO items VALUES ('late');")
                    .unwrap();
                locked_tx.send(()).unwrap();
                let met = busy_rx.recv_timeout(Duration::from_secs(5)).is_ok();
                w.execute_batch("COMMIT").unwrap();
                met
            }
        });
        locked_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut src = Connection::open(&path).unwrap();
        src.busy_handler(Some(on_busy)).unwrap();
        let mut out = Connection::open(format!("{h}/copy.db")).unwrap();
        let res = copy_and_check(&src, &mut out);
        *BUSY.lock().unwrap() = None;
        assert!(
            writer.join().unwrap(),
            "the first backup step never met the lock"
        );
        assert_eq!(res.unwrap(), ("ok".to_string(), 2));
        let mut q = out
            .prepare("SELECT title FROM items ORDER BY title")
            .unwrap();
        let titles: Vec<String> = q
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(titles, ["late", "seed"]);
    }
}
