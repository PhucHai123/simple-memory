# Changelog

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
