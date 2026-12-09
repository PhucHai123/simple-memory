//! Claude Code auto-memory files (`<root>/<project-dir>/memory/*.md`) parsed into items.
//! A file: optional frontmatter between the first two `---` lines (nested `metadata:` block with
//! `type`, `tag`, `evidence`, `as_of`, `modified`), then the body. The repo is resolved by the
//! caller.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use saphyr::{ScalarOwned, YamlOwned};

use crate::core::item::{Item, check_stored_as_of, epoch_to_as_of, new_item_id, validate_as_of};
use crate::core::path::{file_name_str, glob_pattern, path_mtime, path_stem, sorted_pathbufs};
use crate::core::refs::item_refs;
use crate::core::tags::VALID_TAGS;
use crate::error::{Base, SmError};
use crate::sources::TextLines;
use crate::sources::tasklog::{load_yaml_single, read_utf8_strict, yaml_to_str, yaml11_timestamp};

pub const SOURCE_PREFIX: &str = "automemory:";
const FALLBACK_KEYS: [&str; 7] = [
    "name",
    "description",
    "type",
    "tag",
    "evidence",
    "as_of",
    "modified",
];
static FALLBACK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"^\s*({}):\s*(.*?)\s*$", FALLBACK_KEYS.join("|")))
        .expect("fallback pattern")
});
const CWD_SCAN_LINES: usize = 200;

/// The `MemoryFile` dataclass.
#[derive(Clone, Debug, PartialEq)]
pub struct MemoryFile {
    pub path: PathBuf,
    pub project_dir: String,
    pub name: String,
    pub title: String,
    pub body: String,
    pub type_: String,
    pub tag: String,
    pub evidence: String,
    pub as_of: String,
    pub yaml_error: bool,
}

impl MemoryFile {
    /// `MemoryFile.source`.
    pub fn source(&self) -> String {
        format!(
            "{SOURCE_PREFIX}{}/{}",
            self.project_dir,
            file_name_str(&self.path)
        )
    }
}

/// `discover(root)`: every memory file except the MEMORY.md index; a missing root is an error,
/// never zero files.
pub fn discover(root: &Path) -> Result<Vec<PathBuf>, SmError> {
    if !root.is_dir() {
        return Err(SmError::new(
            Base::Os,
            "FileNotFoundError",
            format!("automemory root not found: {}", root.display()),
        ));
    }
    let found = glob_pattern(root, "*/memory/*.md")?
        .into_iter()
        .filter(|p| file_name_str(p) != "MEMORY.md" && p.is_file())
        .collect();
    Ok(sorted_pathbufs(found))
}

fn split_lines(text: &str, keepends: bool) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            let end = if keepends { i + 1 } else { i };
            lines.push(&text[start..end]);
            i += 1;
            start = i;
        } else if bytes[i] == b'\r' {
            let step = if bytes.get(i + 1) == Some(&b'\n') {
                2
            } else {
                1
            };
            let end = if keepends { i + step } else { i };
            lines.push(&text[start..end]);
            i += step;
            start = i;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        lines.push(&text[start..]);
    }
    lines
}

fn split_frontmatter(text: &str) -> (Option<String>, String) {
    let lines = split_lines(text, true);
    if lines.is_empty() || lines[0].trim() != "---" {
        return (None, text.to_string());
    }
    for i in 1..lines.len() {
        if lines[i].trim() == "---" {
            return (Some(lines[1..i].concat()), lines[i + 1..].concat());
        }
    }
    (None, text.to_string())
}

fn unquote(value: &str) -> String {
    let v = value.trim();
    let chars: Vec<char> = v.chars().collect();
    if chars.len() >= 2
        && chars[0] == chars[chars.len() - 1]
        && (chars[0] == '"' || chars[0] == '\'')
    {
        return chars[1..chars.len() - 1].iter().collect();
    }
    v.to_string()
}

type Fields = IndexMap<String, YamlOwned>;

/// Frontmatter keys, `metadata:` keys winning; on any error of the YAML loader, the known keys
/// read line by line.
fn fields(front: &str) -> (Fields, bool) {
    let data = match load_yaml_single(front) {
        Ok(v) => v,
        Err(_) => {
            let mut found = Fields::new();
            for line in split_lines(front, false) {
                if let Some(caps) = FALLBACK_RE.captures(line) {
                    // the last line wins, so a nested metadata key beats a top-level one
                    let key = caps.get(1).expect("group 1 always takes part").as_str();
                    let val = caps.get(2).map_or("", |m| m.as_str());
                    found.insert(
                        key.to_string(),
                        YamlOwned::Value(ScalarOwned::String(unquote(val))),
                    );
                }
            }
            return (found, true);
        }
    };
    let YamlOwned::Mapping(mut data) = data else {
        return (Fields::new(), false);
    };
    let meta = data.remove(&YamlOwned::Value(ScalarOwned::String("metadata".into())));
    let mut merged = Fields::new();
    for (k, v) in data {
        merged.insert(yaml_to_str(&k), v);
    }
    if let Some(YamlOwned::Mapping(meta)) = meta {
        for (k, v) in meta {
            merged.insert(yaml_to_str(&k), v);
        }
    }
    (merged, false)
}

/// A non-blank YAML string (YAML 1.2 keeps dates and datetimes as strings) as a local ISO
/// timestamp; None when it is not one (a ValueError), while other errors (OverflowError) raise.
fn as_of_of(value: Option<&YamlOwned>) -> Result<Option<String>, SmError> {
    let text = match value {
        Some(YamlOwned::Value(ScalarOwned::String(s))) if !s.trim().is_empty() => s.as_str(),
        _ => return Ok(None),
    };
    let text = yaml11_timestamp(text).unwrap_or_else(|| text.to_string());
    match validate_as_of(Some(&text), false, false) {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.is(Base::Value) => Ok(None),
        Err(e) => Err(e),
    }
}

/// `str(value)` with runs of whitespace as one space; None is "".
fn text_of(value: Option<&YamlOwned>) -> String {
    match value {
        None | Some(YamlOwned::Value(ScalarOwned::Null)) | Some(YamlOwned::BadValue) => {
            String::new()
        }
        Some(v) => yaml_to_str(v)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// `parse_memory_file(path)`: raises on a file that is not UTF-8, a field that cannot convert, or
/// a note with no name, description or body (its item would hold only the file name).
pub fn parse_memory_file(path: &Path) -> Result<MemoryFile, SmError> {
    let text = read_utf8_strict(path)?;
    let (front, body) = split_frontmatter(&text);
    let (fields, yaml_error) = match &front {
        Some(f) => fields(f),
        None => (Fields::new(), false),
    };
    let get = |k: &str| fields.get(k);
    let name = text_of(get("name"));
    let description = text_of(get("description"));
    if [&name, &description, &body]
        .iter()
        .all(|t| t.trim().is_empty())
    {
        return Err(SmError::value(
            "the note has no name, no description and no text after its front matter",
        ));
    }
    let name = match name {
        n if n.is_empty() => path_stem(path).to_string(),
        n => n,
    };
    let title = match description {
        t if t.is_empty() => name.clone(),
        t => t,
    };
    let raw_tag = text_of(get("tag")).to_lowercase();
    let as_of = match as_of_of(get("modified"))? {
        Some(v) => v,
        None => match as_of_of(get("as_of"))? {
            Some(v) => v,
            None => epoch_to_as_of(path_mtime(path)?)?,
        },
    };
    check_stored_as_of(&as_of)?;
    let type_ = match text_of(get("type")).to_lowercase() {
        t if t.is_empty() => "unknown".to_string(),
        t => t,
    };
    Ok(MemoryFile {
        path: path.to_path_buf(),
        project_dir: path
            .parent()
            .and_then(Path::parent)
            .map_or("", file_name_str)
            .to_string(),
        name,
        body: match body.trim() {
            "" => title.clone(),
            b => b.to_string(),
        },
        title,
        type_,
        tag: if VALID_TAGS.contains(&raw_tag.as_str()) {
            raw_tag
        } else {
            "assumed".into()
        },
        evidence: text_of(get("evidence")),
        as_of,
        yaml_error,
    })
}

/// `to_item(mf, repo)`.
pub fn to_item(mf: &MemoryFile, repo: &str) -> Item {
    let kind = if mf.type_ == "feedback" {
        "decision"
    } else {
        "fact"
    };
    let mut tags: Vec<&str> = Vec::new();
    for t in ["automemory", mf.type_.as_str(), mf.name.as_str()] {
        if !tags.contains(&t) {
            tags.push(t);
        }
    }
    let id = new_item_id(None);
    Item {
        refs: item_refs("", &mf.title, &mf.body, &mf.evidence),
        tags: tags.join(", "),
        source: mf.source(),
        evidence: if mf.evidence.is_empty() {
            mf.path.to_string_lossy().into_owned()
        } else {
            mf.evidence.clone()
        },
        as_of: mf.as_of.clone(),
        ..Item::bare(&id, repo, kind, &mf.title, &mf.body, &mf.tag)
    }
    .post_init()
}

/// `transcript_cwd(project)`: the `cwd` of the first transcript line that has one, newest
/// transcript first.
pub fn transcript_cwd(project: &Path) -> Result<Option<String>, SmError> {
    let mut transcripts = Vec::new();
    for p in glob_pattern(project, "*.jsonl")? {
        let t = path_mtime(&p)?;
        transcripts.push((t, p));
    }
    // sorted(..., reverse=True) is stable: equal times keep the glob order.
    transcripts.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (_, t) in &transcripts {
        let mut lines = TextLines::open_path(t)?;
        let mut n = 0;
        while let Some(line) = lines.next_line()? {
            if n >= CWD_SCAN_LINES {
                break;
            }
            n += 1;
            let Ok(row) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            if let Some(cwd) = row.get("cwd").and_then(serde_json::Value::as_str)
                && !cwd.trim().is_empty()
            {
                return Ok(Some(cwd.trim().to_string()));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(dir: &Path, rel: &str, text: &str) -> PathBuf {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, text).unwrap();
        p
    }

    fn set_mtime(p: &Path, secs: u64) {
        let f = fs::File::options().write(true).open(p).unwrap();
        f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
            .unwrap();
    }

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir_in(crate::sources::TEST_TMP).unwrap()
    }

    const FULL: &str = "---\nname: alpha-rule\ndescription: \"Alpha rule: keep B short\"\nmetadata:\n  type: feedback\n  tag: client-stated\n  \
        evidence: \"owner in chat, 2026-10-01\"\n  as_of: 2026-10-01T08:00+00:00\n  modified: 2026-10-02T01:30:00.250Z\n---\n\nKeep B short.\n";

    // Ports of the Python auto-memory parse tests, one test each.
    #[test]
    fn parse_keeps_metadata_and_maps_feedback_to_decision() {
        let d = tmp();
        let mf = parse_memory_file(&write(d.path(), "proj-a/memory/alpha-rule.md", FULL)).unwrap();
        let item = to_item(&mf, "r1");
        assert_eq!(
            (item.kind.as_str(), item.title.as_str(), item.body.as_str()),
            ("decision", "Alpha rule: keep B short", "Keep B short.")
        );
        assert_eq!(
            (item.tag.as_str(), item.evidence.as_str()),
            ("client-stated", "owner in chat, 2026-10-01")
        );
        assert_eq!(
            item.as_of,
            crate::core::item::validate_as_of(Some("2026-10-02T01:30:00Z"), false, false).unwrap(),
            "modified wins over as_of"
        );
        assert_eq!(item.source, "automemory:proj-a/alpha-rule.md");
        assert_eq!(item.tags, "automemory, feedback, alpha-rule");
        assert_eq!(item.repo, "r1");
        assert!(!mf.yaml_error);
    }

    #[test]
    fn parse_tag_outside_the_eight_becomes_assumed() {
        let d = tmp();
        for (meta, tag) in [
            ("  tag: unconfirmed\n", "assumed"),
            ("  tag: decision\n", "assumed"),
            ("", "assumed"),
            ("  tag: Verified\n", "verified"),
        ] {
            let f = write(
                d.path(),
                "p/memory/x.md",
                &format!("---\nname: x\nmetadata:\n  type: project\n{meta}---\nBody x\n"),
            );
            let item = to_item(&parse_memory_file(&f).unwrap(), "r1");
            assert_eq!(item.tag, tag, "{meta:?}");
            assert_eq!(
                item.evidence,
                f.to_str().unwrap(),
                "no metadata.evidence: the file path is the evidence"
            );
            assert_eq!(item.kind, "fact");
        }
    }

    #[test]
    fn parse_as_of_falls_back_to_as_of_then_mtime() {
        let d = tmp();
        let f = write(
            d.path(),
            "p/memory/d.md",
            "---\nname: d\nmetadata:\n  type: user\n  as_of: 2026-09-05\n---\nD\n",
        );
        assert_eq!(
            parse_memory_file(&f).unwrap().as_of,
            crate::core::item::validate_as_of(Some("2026-09-05"), false, false).unwrap(),
            "an unquoted YAML date is a date object"
        );
        let g = write(
            d.path(),
            "p/memory/m.md",
            "---\nname: m\nmetadata:\n  modified: not a date\n---\nM\n",
        );
        set_mtime(&g, 1_767_225_600); // 2026-01-01T00:00:00Z
        assert_eq!(
            parse_memory_file(&g).unwrap().as_of,
            crate::core::item::epoch_to_as_of(1_767_225_600.0).unwrap()
        );
    }

    #[test]
    fn parse_yaml_error_reads_known_lines_and_strips_frontmatter() {
        let d = tmp();
        let f = write(
            d.path(),
            "p/memory/bad.md",
            "---\nname: bad\ndescription: Rule: a colon breaks YAML: here\nmetadata:\n  type: feedback\n  tag: verified\n  evidence: run 1\n---\nThe body.\n",
        );
        let mf = parse_memory_file(&f).unwrap();
        let item = to_item(&mf, "r1");
        assert!(mf.yaml_error);
        assert_eq!(
            (
                item.kind.as_str(),
                item.title.as_str(),
                item.body.as_str(),
                item.tag.as_str()
            ),
            (
                "decision",
                "Rule: a colon breaks YAML: here",
                "The body.",
                "verified"
            )
        );
    }

    #[test]
    fn parse_without_frontmatter_uses_stem_and_whole_text() {
        let d = tmp();
        let item = to_item(
            &parse_memory_file(&write(
                d.path(),
                "p/memory/plain-note.md",
                "Note: café crème\nline 2\n",
            ))
            .unwrap(),
            "r1",
        );
        assert_eq!(
            (
                item.title.as_str(),
                item.body.as_str(),
                item.kind.as_str(),
                item.tags.as_str()
            ),
            (
                "plain-note",
                "Note: café crème\nline 2",
                "fact",
                "automemory, unknown, plain-note"
            )
        );
    }

    #[test]
    fn parse_non_utf8_raises() {
        let d = tmp();
        let f = write(d.path(), "p/memory/latin.md", "");
        fs::write(&f, b"caf\xe9\n").unwrap();
        assert_eq!(
            parse_memory_file(&f).unwrap_err().python_name(),
            "UnicodeDecodeError"
        );
    }

    #[test]
    fn discover_skips_index_and_fails_on_missing_root() {
        let d = tmp();
        write(d.path(), "p/memory/MEMORY.md", "- index\n");
        let a = write(d.path(), "p/memory/a.md", "A\n");
        write(d.path(), "p/other/b.md", "B\n");
        let root = d.path();
        assert_eq!(discover(root).unwrap(), [a]);
        let e = discover(&root.join("nope")).unwrap_err();
        assert_eq!(
            e.python_text(),
            format!(
                "FileNotFoundError: automemory root not found: {}/nope",
                root.display()
            )
        );
    }

    #[test]
    fn transcript_cwd_reads_newest_transcript_first() {
        let d = tmp();
        let old = write(d.path(), "p/old.jsonl", "{\"cwd\": \"/a/old\"}\n");
        let new = write(
            d.path(),
            "p/new.jsonl",
            "{\"type\": \"x\"}\nnot json \"cwd\"\n{\"cwd\": \"/a/new\"}\n",
        );
        set_mtime(&old, 1_000);
        set_mtime(&new, 2_000);
        let root = d.path();
        assert_eq!(
            transcript_cwd(&root.join("p")).unwrap().as_deref(),
            Some("/a/new")
        );
        assert_eq!(transcript_cwd(&root.join("empty")).unwrap(), None);
    }

    #[test]
    fn parse_odd_frontmatter_shapes() {
        let d = tmp();
        let open = parse_memory_file(&write(d.path(), "p/memory/open.md", "---\nname: x\nBody\n"))
            .unwrap();
        assert_eq!(
            (open.body.as_str(), open.name.as_str()),
            ("---\nname: x\nBody", "open"),
            "no closing line: the whole file is the body"
        );
        let mf = parse_memory_file(&write(
            d.path(),
            "p/memory/listy.md",
            "---\n- a\n- b\n---\nL body\n",
        ))
        .unwrap();
        assert_eq!(
            (
                mf.name.as_str(),
                mf.type_.as_str(),
                mf.body.as_str(),
                mf.yaml_error
            ),
            ("listy", "unknown", "L body", false)
        );
        let empty = parse_memory_file(&write(
            d.path(),
            "p/memory/empty.md",
            "---\nname: e\ndescription: Only a title\n---\n\n",
        ))
        .unwrap();
        assert_eq!(empty.body, "Only a title");
        for (name, text) in [
            ("blank.md", ""),
            ("typed.md", "---\ntype: user\nname: ''\n---\n \n\n"),
        ] {
            let e =
                parse_memory_file(&write(d.path(), &format!("p/memory/{name}"), text)).unwrap_err();
            assert_eq!(
                e.python_text(),
                "ValueError: the note has no name, no description and no text after its front matter",
                "{name}"
            );
        }
        let both = parse_memory_file(&write(
            d.path(),
            "p/memory/both.md",
            "---\nname: b\ntype: user\ntag: verified\nmetadata:\n  tag: decided\n---\nB\n",
        ))
        .unwrap();
        assert_eq!(
            (both.type_.as_str(), both.tag.as_str()),
            ("user", "decided")
        );
    }

    #[test]
    fn parse_yaml_error_fallback_prefers_the_nested_key() {
        let d = tmp();
        let mf = parse_memory_file(&write(d.path(), "p/memory/n.md", "---\nname: n\ntag: verified\ndescription: a: b: c\nmetadata:\n  tag: decided\n---\nN\n")).unwrap();
        assert_eq!((mf.yaml_error, mf.tag.as_str()), (true, "decided"));
    }

    #[test]
    fn front_matter_with_a_second_document_reads_known_lines() {
        let d = tmp();
        let mf = parse_memory_file(&write(
            d.path(),
            "p/memory/two.md",
            "---\nname: two\ndescription: Two docs\n...\n- &m [x]\n- *m\n---\nT\n",
        ))
        .unwrap();
        assert_eq!(
            (mf.yaml_error, mf.name.as_str(), mf.title.as_str()),
            (true, "two", "Two docs"),
            "the YAML loader refuses the second document, so the known keys are read line by line"
        );
    }

    #[test]
    fn a_field_integer_past_64_bits_keeps_every_digit() {
        let d = tmp();
        let digits = "1".repeat(4301);
        let mf = parse_memory_file(&write(
            d.path(),
            "p/memory/big.md",
            &format!("---\nname: {digits}\ndescription: 98765432109876543210\n---\nB\n"),
        ))
        .unwrap();
        assert_eq!(
            (mf.name.as_str(), mf.title.as_str(), mf.yaml_error),
            (digits.as_str(), "98765432109876543210", false)
        );
    }

    #[test]
    fn modified_and_as_of_read_yaml11_timestamps() {
        let d = tmp();
        let iso = |s: &str| crate::core::item::validate_as_of(Some(s), false, false).unwrap();
        let mf = parse_memory_file(&write(
            d.path(),
            "p/memory/s.md",
            "---\nname: s\nmodified: 2026-10-25 10:30:00 +07:00\n---\nS\n",
        ))
        .unwrap();
        assert_eq!(mf.as_of, iso("2026-10-25T10:30:00+07:00"));
        let mf = parse_memory_file(&write(
            d.path(),
            "p/memory/t.md",
            "---\nname: t\nmetadata:\n  modified: nope\n  as_of: 2026-10-25t10:30:00.25\n---\nT\n",
        ))
        .unwrap();
        assert_eq!(
            mf.as_of,
            iso("2026-10-25T10:30:00.25"),
            "modified is not a date, so as_of is read"
        );
    }

    #[test]
    fn parse_horizontal_rule_without_frontmatter_keeps_whole_text() {
        let d = tmp();
        let mf = parse_memory_file(&write(
            d.path(),
            "p/memory/hr.md",
            "Top line\n---\nname: not frontmatter\n---\nEnd\n",
        ))
        .unwrap();
        assert_eq!(
            (mf.name.as_str(), mf.body.as_str()),
            ("hr", "Top line\n---\nname: not frontmatter\n---\nEnd")
        );
    }

    #[test]
    fn transcript_cwd_reads_only_the_first_200_lines() {
        let d = tmp();
        let old = write(d.path(), "p/old.jsonl", "{\"cwd\": \"/a/old\"}\n");
        let late = write(
            d.path(),
            "p/late.jsonl",
            &("{\"type\": \"x\"}\n".repeat(200) + "{\"cwd\": \"/a/late\"}\n"),
        );
        set_mtime(&old, 1_000);
        set_mtime(&late, 2_000);
        assert_eq!(
            transcript_cwd(&d.path().join("p")).unwrap().as_deref(),
            Some("/a/old")
        );
    }

    // Edge cases beyond the Python suite; expected values from Python 3.15.1.
    #[test]
    fn fallback_unquotes_and_errors_keep_their_class() {
        let d = tmp();
        let mf = parse_memory_file(&write(d.path(), "p/memory/q.md",
            "---\n  name:  'quoted name'  \ndescription: x: y\nmodified: \"2026-03-04T05:06:07+05:00\"\n---\nQ\n")).unwrap();
        assert_eq!(
            (mf.yaml_error, mf.name.as_str(), mf.as_of.as_str()),
            (
                true,
                "quoted name",
                crate::core::item::validate_as_of(Some("2026-03-04T05:06:07+05:00"), false, false)
                    .unwrap()
                    .as_str()
            )
        );
        let mf = parse_memory_file(&write(
            d.path(),
            "p/memory/w.md",
            "---\nname: \"a\\tb   c\"\ntype: 7\ntag: [x]\n---\n",
        ))
        .unwrap();
        assert_eq!(
            (
                mf.name.as_str(),
                mf.type_.as_str(),
                mf.tag.as_str(),
                mf.body.as_str()
            ),
            ("a b c", "7", "assumed", "a b c")
        );
        // YAML 1.2 reads an invalid date as a string and validate_as_of falls back to mtime.
        let m_path = write(
            d.path(),
            "p/memory/m.md",
            "---\nmodified: 2026-13-01\n---\nM\n",
        );
        set_mtime(&m_path, 1_767_225_600);
        let mf = parse_memory_file(&m_path).unwrap();
        assert_eq!(
            (mf.yaml_error, mf.name.as_str(), mf.body.as_str()),
            (false, "m", "M")
        );
        assert_eq!(
            mf.as_of,
            crate::core::item::epoch_to_as_of(1_767_225_600.0).unwrap()
        );
        let e = parse_memory_file(&write(
            d.path(),
            "p/memory/o.md",
            "---\nmodified: '9999-12-31T23:00:00-05:00'\n---\nO\n",
        ))
        .unwrap_err();
        assert_eq!(
            e.python_text(),
            "OverflowError: date value out of range",
            "only a ValueError falls through to the next as_of"
        );
    }

    #[test]
    fn transcript_cwd_errors_and_crlf() {
        let d = tmp();
        let p = d.path().join("p");
        fs::create_dir_all(p.join("dir.jsonl")).unwrap();
        let root = p.clone();
        assert_eq!(
            transcript_cwd(&root).unwrap_err().python_name(),
            "IsADirectoryError"
        );
        fs::remove_dir(p.join("dir.jsonl")).unwrap();
        write(
            d.path(),
            "p/c.jsonl",
            "[1]\r{\"cwd\": \"  \"}\r\n{\"cwd\": 5}\r{\"cwd\": \" /c \"}",
        );
        assert_eq!(transcript_cwd(&root).unwrap().as_deref(), Some("/c"));
        std::os::unix::fs::symlink("nowhere", p.join("broken.jsonl")).unwrap();
        assert_eq!(
            transcript_cwd(&root).unwrap_err().python_name(),
            "FileNotFoundError"
        );
    }
}
