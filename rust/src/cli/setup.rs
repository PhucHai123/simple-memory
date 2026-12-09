//! The `init`, `config` and `hooks print` commands.

use clap::ArgMatches;

use crate::cli::CliOut;
use crate::cli::args::str_arg;
use crate::config::{config_toml_value, home_dir_for, load_config_value, unknown_keys};
use crate::error::SmError;
use crate::service::setup::{HOOK_TARGETS, hook_binary, hook_snippet_json, run_init};

pub fn run_init_cmd(out: &mut CliOut) -> Result<i32, SmError> {
    for line in run_init(None)? {
        out.print(&line)?;
    }
    out.print(
        "next: sm hooks print claude-code (or agy), then merge it into the hook file it names",
    )?;
    match load_config_value(None) {
        Ok(_) => out.print(&format!(
            "next: if you have task logs or handoffs, set [upkeep] tasklog_roots and handoff_dirs in {}, then run sm import catch-up",
            home_dir_for(None)?.join("config.toml").display()
        ))?,
        Err(e) => out.eprint(&format!("warning: {}", super::one_line(&e.msg)))?,
    }
    Ok(0)
}

pub fn run_config_cmd(out: &mut CliOut) -> Result<i32, SmError> {
    let cfg = load_config_value(None)?;
    for line in unknown_keys(None)? {
        out.eprint(&line)?;
    }
    out.write(&config_toml_value(&cfg, false)?)?;
    Ok(0)
}

pub fn run_hooks_print_cmd(m: &ArgMatches, out: &mut CliOut) -> Result<i32, SmError> {
    let harness = str_arg(m, "harness");
    let (binary, note) = hook_binary()?;
    if let Some(note) = note {
        out.eprint(&note)?;
    }
    let snippet = hook_snippet_json(harness, &binary)?;
    let rendered =
        serde_json::to_string_pretty(&snippet).map_err(|e| SmError::value(e.to_string()))?;
    out.print(&rendered)?;
    let target = HOOK_TARGETS
        .iter()
        .find(|(k, _)| *k == harness)
        .map(|(_, t)| *t);
    let Some(target) = target else {
        return Err(SmError::key(harness));
    };
    out.eprint(&format!("merge into {target}"))?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use crate::cli::CliOut;

    fn run(argv: &[&str]) -> (i32, String, String) {
        let mut out = CliOut::capture();
        let code = crate::cli::run(
            &argv.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            &mut out,
        );
        out.finish(code);
        let (o, e) = out.captured();
        (code, o, e)
    }

    /// The `sm` on PATH is this binary, so `hooks print` adds no note about it. PATH is the
    /// process's, so the check runs in a child test process.
    #[test]
    fn hooks_print_names_the_file_to_merge_into_and_refuses_an_unknown_harness() {
        if std::env::var_os("SM_HOOKS_PRINT_CHILD").is_none() {
            let d = tempfile::tempdir().unwrap();
            let exe = std::env::current_exe().unwrap();
            std::os::unix::fs::symlink(&exe, d.path().join("sm")).unwrap();
            let name = "cli::setup::tests::hooks_print_names_the_file_to_merge_into_and_refuses_an_unknown_harness";
            let st = std::process::Command::new(exe)
                .args([name, "--exact", "--quiet"])
                .env("PATH", d.path())
                .env("SM_HOOKS_PRINT_CHILD", "1")
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&st.stdout);
            assert!(st.status.success() && text.contains("1 passed"), "{text}");
            return;
        }
        let (code, stdout, stderr) = run(&["hooks", "print", "mcp"]);
        assert_eq!(code, 0);
        assert!(
            stdout.starts_with(
                "{\n  \"mcpServers\": {\n    \"simple-memory\": {\n      \"type\": \"stdio\",\n"
            ),
            "{stdout}"
        );
        assert!(
            stdout.ends_with("      \"args\": [\n        \"mcp\"\n      ]\n    }\n  }\n}\n"),
            "{stdout}"
        );
        assert_eq!(
            stderr,
            "merge into the top level of a project's .mcp.json (or of another MCP client's config): the fragment already holds the \"mcpServers\" key\n"
        );
        let (code, _, stderr) = run(&["hooks", "print", "vim"]);
        assert_eq!(code, 2);
        assert!(
            stderr.contains("invalid value 'vim'")
                && stderr.contains("claude-code")
                && stderr.contains("agy")
                && stderr.contains("mcp"),
            "{stderr}"
        );
    }
}
