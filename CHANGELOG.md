# Changelog

## 0.8.0

### Changed

- The command line parser is now clap. `--help` pages have a new layout, parser errors read differently, and an option can no longer be shortened (`--lim` for `--limit` is now an unknown argument). Exit codes stay the same. For example, `sm query x --bogus` printed `sm query: error: unrecognized arguments: --bogus; see sm query --help` after a usage line, and now prints `error: unexpected argument '--bogus' found`, then a tip, a usage line and `For more information, try '--help'.`
- `sm -v=1` now prints the version and exits 0 (it exited 2).
- Task log and auto-memory YAML is read as YAML 1.2. A value that YAML 1.1 read as a boolean, a date or a special number now changes: `yes`, `no`, `on` and `off` stay as written (they became `True` and `False`); an impossible date such as `2026-13-01` is text, so the file imports instead of being refused; `1_000`, `1:30` and `0b101` stay as written (they became 1000, 90 and 5); `017` and `0777` are read as decimal 17 and 777 (they were octal 15 and 511), and `0o17` is 15 (it was text). A flow list or mapping nested more than 255 levels deep is refused. A number with a decimal point and an unsigned exponent, such as `1.5e3`, is now a number and prints as `1500.0` (YAML 1.1 kept it as written). A date or time inside a body stays as written (`2026-10-25T10:30:00Z` read `2026-10-25 10:30:00+00:00`); `as_of` and `modified` still read every YAML 1.1 date and time form. A tag outside the YAML 1.2 core schema refuses the file, as unknown tags did before; `!!binary`, `!!set`, `!!omap`, `!!pairs` and `!!timestamp`, which imported before, are now refused too, and so is a core tag on a value that does not fit it (`!!bool yes`). A mapping with two merge keys `<<` is refused (one `<<` with a list of mappings still merges). A plain `<<` or `=` that is not a merge key is text (it was refused), and `commits: 2026-10-25` is one commit id (it was refused). Other values import as before.
- Word matching next to Unicode combining marks follows Rust's standard rules: a word character is a letter or digit by `char::is_alphanumeric`, or `_`. Case folding is unchanged.
- Parse errors from JSON input read differently. A hook payload of `not json` gave `sm hook: Expecting value: line 1 column 1 (char 0)` and now gives `sm hook: expected ident at line 1 column 2`.

### Fixed

- A lone surrogate escape such as `\udc80` in a hook prompt or a JSONL import no longer fails. It is read as U+FFFD, as a lone `\ud83d` already was.

## 0.7.0

### Removed

- `sm query --recent` and the `recent` argument of MCP `memory_query`. Use `--bias recency`, or `--since 7d` to keep only recent items.
- `-term` and `-"phrase"` exclusions in `sm query`. A word that starts with `-` after the query is now an unknown option (exit 2). After `--`, it is searched as written. Use `--kind`, `--tag`, `--source` or `--since` to narrow results.
- The `sm search` alias. Use `sm query`.
- `[keyword_aliases]` in config.toml. A query no longer expands to other words; put the words you search for in the item. `sm config`, `sm doctor` and catch-up name a leftover `[keyword_aliases]` section as unknown, and it is ignored. `[repo_aliases]` stays.
- The overlap warning after `sm put` and `sm amend`, and the `overlaps` field of MCP `memory_put` and `memory_amend`. Use `sm upkeep --report` to find near-duplicates. A put with the same body as an active item in the same repo still returns that item's id.
- `sm import legacy`. No replacement: `legacy:` items already in a store stay.

### Changed

- `sm query` and MCP `memory_query` return 6 hits by default (was 4).
- The `sm query` text header shows `as_of=` as a date and the match reason only; `source=` moved to `sm show`. `sm list` text uses the same header.
- The `sm query` text budget grows with the hits: 600 characters per hit, at least 2,400.
- The text `next:` line offers `sm show` only. JSON still lists both commands.
- `sm show` text leaves out empty fields, the `active` status, and a title the body repeats.
- A comma in `sm retire --reason` becomes `;` instead of failing.
- `sm related` item lines show the date, like `sm query` and `sm list`.
- `sm query --all --repo R` notes that items of R get the current-repo boost.
- A missing term that only other repos hold, outside your filters, says both instead of `term=0`. JSON `missing` names what hid it.
- The query footer prints one `--all` command, and a hyphenated word is one missing term.
- The no-scopes hint gives the line to add under the one `[scopes]` header.
- `sm doctor` restore steps skip an empty backup when an older one holds items.
- Catch-up writes session cards for Antigravity CLI (`agy`) conversations, tagged `derived`.
- Imports no longer add `unassigned` copies of items a known repo holds; repo discovery prefers a `.git` checkout.
- Secret redaction matches key names in ASCII case only.
- New `memory-maintenance` skill with a read-only store audit script.
