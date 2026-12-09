//! A stdout that cannot take the output (a closed reader, a read-only descriptor, a full disk)
//! makes every command exit 1 with one `error: ...` line on stderr, never 0 with lost output.

mod common;

use std::fs::File;
use std::path::Path;
use std::process::{Command, Stdio};

/// `sm <args>` with stdout set to `stdout` and stdin to `stdin`: (exit code, stderr).
fn sm_to(home: &Path, args: &[&str], stdout: Stdio, stdin: Stdio) -> (i32, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_sm"))
        .args(args)
        .env("HOME", home.parent().unwrap())
        .env("SIMPLE_MEMORY_HOME", home)
        .env("SM_NO_UPDATE_CHECK", "1")
        .stdin(stdin)
        .stdout(stdout)
        .stderr(Stdio::piped())
        .output()
        .expect("spawn sm");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8(out.stderr).expect("utf-8 stderr"),
    )
}

/// A pipe whose read end is already closed, so the first write gets EPIPE.
fn closed_reader() -> Stdio {
    let (reader, writer) = std::io::pipe().expect("pipe");
    drop(reader);
    writer.into()
}

fn error_lines(stderr: &str) -> Vec<&str> {
    stderr.lines().filter(|l| l.starts_with("error:")).collect()
}

/// A home holding one short item, and one holding past 64 KiB of export, so both the exit-time
/// flush and a write in the middle of the output fail.
fn homes(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let small = dir.join("small/.sm");
    common::put(
        &small,
        &[
            "--repo",
            "r",
            "--tag",
            "executed",
            "--evidence",
            "x",
            "alpha beta",
        ],
    );
    let large = dir.join("large/.sm");
    for i in 0..20 {
        let body = format!("item {i} {}", "word ".repeat(800));
        common::put(
            &large,
            &["--repo", "r", "--tag", "executed", "--evidence", "x", &body],
        );
    }
    (small, large)
}

#[test]
fn closed_reader_exits_1_with_one_error_line() {
    let dir = tempfile::tempdir().unwrap();
    let (small, large) = homes(dir.path());
    let cases: [(&Path, &[&str]); 6] = [
        (&small, &["export", "--all"]),
        (&large, &["export", "--all"]),
        (&small, &["query", "alpha", "--repo", "r"]),
        (&small, &["list", "--repo", "r", "--format", "json"]),
        (&small, &["--help"]),
        (&small, &["hooks", "print", "claude-code"]),
    ];
    for (home, args) in cases {
        let (code, err) = sm_to(home, args, closed_reader(), Stdio::null());
        assert_eq!(code, 1, "{args:?}: {err}");
        assert_eq!(
            error_lines(&err),
            ["error: [Errno 32] Broken pipe"],
            "{args:?}: {err}"
        );
    }
}

#[test]
fn mcp_with_a_closed_client_exits_1_with_one_error_line() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join(".sm");
    let req = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;
    let input = dir.path().join("req.jsonl");
    std::fs::write(&input, format!("{req}\n{req}\n")).unwrap();
    let stdin = File::open(&input).unwrap();
    let (code, err) = sm_to(&home, &["mcp"], closed_reader(), stdin.into());
    assert_eq!(code, 1, "{err}");
    assert_eq!(
        error_lines(&err),
        ["error: [Errno 32] Broken pipe"],
        "{err}"
    );
    assert!(!err.contains("Traceback"), "{err}");
}

/// A descriptor open for reading only refuses writes on macOS and Linux alike (EBADF), which
/// `std::io::stdout()` alone would report as written.
#[test]
fn read_only_stdout_exits_1_with_one_error_line() {
    let dir = tempfile::tempdir().unwrap();
    let (small, large) = homes(dir.path());
    let ro = dir.path().join("ro");
    std::fs::write(&ro, "").unwrap();
    for home in [&small, &large] {
        let stdout = File::open(&ro).unwrap();
        let (code, err) = sm_to(home, &["export", "--all"], stdout.into(), Stdio::null());
        assert_eq!(code, 1, "{err}");
        assert_eq!(
            error_lines(&err),
            ["error: [Errno 9] Bad file descriptor"],
            "{err}"
        );
    }
}

/// `/dev/full` takes no bytes (ENOSPC), as a full disk does; Linux only.
#[cfg(target_os = "linux")]
#[test]
fn full_disk_stdout_exits_1_with_one_error_line() {
    let dir = tempfile::tempdir().unwrap();
    let (small, large) = homes(dir.path());
    for home in [&small, &large] {
        let stdout = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        let (code, err) = sm_to(home, &["export", "--all"], stdout.into(), Stdio::null());
        assert_eq!(code, 1, "{err}");
        assert_eq!(
            error_lines(&err),
            ["error: [Errno 28] No space left on device"],
            "{err}"
        );
    }
}
