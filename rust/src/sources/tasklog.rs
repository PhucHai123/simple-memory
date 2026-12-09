use std::borrow::Cow;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use saphyr::{MappingOwned, ScalarOwned, ScalarStyle, Tag, YamlLoader, YamlOwned};
use saphyr_parser::{BufferedInput, Parser};

use crate::core::item::{Item, check_stored_as_of, epoch_to_as_of, new_item_id, validate_as_of};
use crate::core::path::sorted_pathbufs;
use crate::core::refs::{RefsArg, extract_refs, merge_refs};
use crate::core::tags::append_tag;
use crate::error::{Base, SmError};
use crate::sources::{PathScan, file_error, parse_each_paths};

/// A YAML 1.1 timestamp (the PyYAML resolver and constructor patterns): a date, or a date and
/// time with `T`, `t` or spaces between, optional fraction, and an optional `Z` or offset that
/// may follow a space and may be one or two hour digits.
static YAML11_TIMESTAMP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:([0-9]{4})-([0-9]{2})-([0-9]{2})|([0-9]{4})-([0-9]{1,2})-([0-9]{1,2})(?:[Tt]|[ \t]+)([0-9]{1,2}):([0-9]{2}):([0-9]{2})(?:\.([0-9]*))?(?:[ \t]*(Z|([-+])([0-9]{1,2})(?::([0-9]{2}))?))?)$",
    )
    .expect("YAML 1.1 timestamp pattern compiles")
});

/// `as_of` and `modified` written as a YAML 1.1 timestamp, as the YAML 1.1 loader gave it to
/// `validate_as_of` (Python `str` of its date or datetime). YAML 1.2 reads these as text, and
/// forms such as `2026-10-25 10:30:00 +07:00` or a lowercase `t` are not ISO 8601, so the date
/// was lost to the file's mtime. None for any other text.
pub(crate) fn yaml11_timestamp(text: &str) -> Option<String> {
    let c = YAML11_TIMESTAMP_RE.captures(text)?;
    if c.get(1).is_some() {
        return Some(text.to_string());
    }
    let num = |i: usize| {
        c.get(i)
            .map_or(0, |m| m.as_str().parse::<u32>().unwrap_or(0))
    };
    let mut out = format!(
        "{}-{:02}-{:02} {:02}:{:02}:{:02}",
        &c[4],
        num(5),
        num(6),
        num(7),
        num(8),
        num(9)
    );
    let fraction = c.get(10).map_or("", |m| m.as_str());
    if fraction.bytes().any(|b| b != b'0') {
        let micro: String = fraction
            .chars()
            .chain(std::iter::repeat('0'))
            .take(6)
            .collect();
        out.push('.');
        out.push_str(&micro);
    }
    match c.get(12) {
        Some(sign) => out.push_str(&format!("{}{:02}:{:02}", sign.as_str(), num(13), num(14))),
        None if c.get(11).is_some() => out.push_str("+00:00"),
        None => {}
    }
    Some(out)
}

/// Read a file as strict UTF-8, preserving OS error classes and `UnicodeDecodeError`.
pub(crate) fn read_utf8_strict(path: &Path) -> Result<String, SmError> {
    let bytes = std::fs::read(path).map_err(|e| SmError::from_io(&e, Some(path)))?;
    String::from_utf8(bytes).map_err(|e| {
        let pos = e.utf8_error().valid_up_to();
        let b = e.as_bytes()[pos];
        SmError::new(
            Base::Value,
            "UnicodeDecodeError",
            format!(
                "'utf-8' codec can't decode byte 0x{b:02x} in position {pos}: invalid start byte"
            ),
        )
    })
}

/// Plain scalar matching `[+-]?[0-9]+[eE][+-]?[0-9]+` (no decimal point): YAML 1.1 kept these
/// as strings, preventing short hex git SHAs like `408002e1` or `6e421836` from becoming floats or `inf`.
fn is_dotless_exponent(s: &str) -> bool {
    let body = s.strip_prefix(['+', '-']).unwrap_or(s);
    let Some((mant, exp)) = body.split_once(['e', 'E']) else {
        return false;
    };
    let exp = exp.strip_prefix(['+', '-']).unwrap_or(exp);
    !mant.is_empty()
        && !exp.is_empty()
        && mant.bytes().all(|b| b.is_ascii_digit())
        && exp.bytes().all(|b| b.is_ascii_digit())
}

/// Plain scalar with a leading zero and a non-octal digit (e.g. `08047812`): YAML 1.1 kept these
/// as strings, preserving leading zeros on all-digit git SHAs.
fn is_leading_zero_non_octal(s: &str) -> bool {
    let body = s.strip_prefix(['+', '-']).unwrap_or(s);
    body.len() > 1
        && body.starts_with('0')
        && body.bytes().all(|b| b.is_ascii_digit())
        && body.bytes().any(|b| b == b'8' || b == b'9')
}

/// Plain decimal integer outside the i64 range: saphyr reads it as a float, so
/// `12345678901234567890` became `12345678901234567000.0`. YAML 1.1 read it as a whole number
/// and printed every digit; it stays text as written (see `big_int`).
fn is_int_past_i64(s: &str) -> bool {
    let body = s.strip_prefix(['+', '-']).unwrap_or(s);
    !body.is_empty() && body.bytes().all(|b| b.is_ascii_digit()) && s.parse::<i64>().is_err()
}

/// A whole number past 64 bits: its text as written, under the core `int` tag so that inside a
/// list or mapping it prints bare like any number (`[12345678901234567890]`), not quoted.
fn big_int(raw: String) -> YamlOwned {
    YamlOwned::Tagged(
        Tag {
            handle: "tag:yaml.org,2002:".into(),
            suffix: "int".into(),
        },
        Box::new(YamlOwned::Value(ScalarOwned::String(raw))),
    )
}

/// The name of a tag as the YAML 1.1 loader printed it: `!foo`, `tag:yaml.org,2002:binary`.
fn tag_name(tag: &Tag) -> String {
    format!("{}{}", tag.handle, tag.suffix)
}

/// The tags a node of this kind may carry: the non-specific `!` and the YAML 1.2 core schema
/// tags for the kind. Any other tag (`!foo`, `!!python/name:...`, `!!binary`, `!!set`,
/// `!!omap`, `!!timestamp`) has no constructor here, and dropping or reshaping its value
/// would import something other than what was written, so the file is refused.
fn tag_fits(tag: &Tag, kinds: &[&str]) -> bool {
    // saphyr gives the non-specific `!` as an empty handle and the suffix `!`
    (tag.handle.is_empty() && tag.suffix == "!")
        || core_kind(tag).is_some_and(|kind| kinds.contains(&kind))
}

/// The kind a YAML core schema tag names (`int` for `!!int`), whether written short or verbatim
/// (`!<tag:yaml.org,2002:int>`, which saphyr gives as an empty handle and the whole tag as the
/// suffix). None for any other tag.
fn core_kind(tag: &Tag) -> Option<&str> {
    if tag.is_yaml_core_schema() {
        return Some(tag.suffix.as_str());
    }
    // a shorthand suffix cannot hold the `,`, so only a verbatim tag reaches here
    tag.suffix.strip_prefix("tag:yaml.org,2002:")
}

/// A plain `<<` mapping key: the YAML 1.1 merge key.
fn is_merge_key(node: &YamlOwned) -> bool {
    matches!(node, YamlOwned::Representation(raw, ScalarStyle::Plain, None) if raw == "<<")
}

/// A scalar with a core schema tag, read as its tag says; a value that does not fit the tag is
/// an error, not a null.
fn resolve_tagged_scalar(
    raw: String,
    style: ScalarStyle,
    tag: &Tag,
) -> Result<ScalarOwned, String> {
    let Some(kind) = core_kind(tag).filter(|_| style == ScalarStyle::Plain) else {
        return Ok(ScalarOwned::String(raw));
    };
    let guess = || ScalarOwned::parse_from_cow(Cow::Borrowed(&raw));
    let read = match kind {
        "str" => Some(ScalarOwned::String(raw.clone())),
        "int" => Some(guess()).filter(|v| matches!(v, ScalarOwned::Integer(_))),
        "bool" => Some(guess()).filter(|v| matches!(v, ScalarOwned::Boolean(_))),
        "null" if raw.is_empty() => Some(ScalarOwned::Null),
        "null" => Some(guess()).filter(|v| matches!(v, ScalarOwned::Null)),
        _ => ScalarOwned::parse_from_cow_and_metadata(
            Cow::Borrowed(&raw),
            style,
            Some(&Cow::Owned(Tag {
                handle: "tag:yaml.org,2002:".into(),
                suffix: kind.into(),
            })),
        ),
    };
    read.ok_or_else(|| format!("could not read {raw:?} as {}", tag_name(tag)))
}

/// Merge the `<<` values into a mapping as the YAML 1.1 loader did: a mapping, or a list of
/// mappings where an earlier one wins; keys written in the mapping win over merged ones; a key
/// keeps the place where it first appears.
fn resolve_mapping(m: MappingOwned) -> Result<YamlOwned, String> {
    if !m.keys().any(is_merge_key) {
        let mut out = MappingOwned::new();
        for (k, v) in m {
            out.insert(resolve_yaml_node(k)?, resolve_yaml_node(v)?);
        }
        return Ok(YamlOwned::Mapping(out));
    }
    let not_mergeable = |found: &YamlOwned| {
        let kind = match found {
            YamlOwned::Sequence(_) => "a list",
            _ => "a scalar",
        };
        format!("expected a mapping or list of mappings for merging, but found {kind}")
    };
    let mut merged: Vec<(YamlOwned, YamlOwned)> = Vec::new();
    let mut own: Vec<(YamlOwned, YamlOwned)> = Vec::new();
    for (k, v) in m {
        if !is_merge_key(&k) {
            own.push((resolve_yaml_node(k)?, resolve_yaml_node(v)?));
            continue;
        }
        match resolve_yaml_node(v)? {
            YamlOwned::Mapping(src) => merged.extend(src),
            YamlOwned::Sequence(xs) => {
                let mut subs = Vec::with_capacity(xs.len());
                for x in xs {
                    match x {
                        YamlOwned::Mapping(src) => subs.push(src),
                        other => return Err(not_mergeable(&other)),
                    }
                }
                for src in subs.into_iter().rev() {
                    merged.extend(src);
                }
            }
            other => return Err(not_mergeable(&other)),
        }
    }
    let mut out = MappingOwned::new();
    for (k, v) in merged.into_iter().chain(own) {
        match out.get_mut(&k) {
            Some(slot) => *slot = v,
            None => {
                out.insert(k, v);
            }
        }
    }
    Ok(YamlOwned::Mapping(out))
}

fn resolve_yaml_node(node: YamlOwned) -> Result<YamlOwned, String> {
    Ok(match node {
        YamlOwned::Representation(raw, style, tag) => {
            if style == ScalarStyle::Plain
                && tag.as_ref().is_none_or(|t| core_kind(t) == Some("int"))
                && is_int_past_i64(&raw)
            {
                return Ok(big_int(raw));
            }
            if let Some(tag) = tag {
                return Ok(YamlOwned::Value(resolve_tagged_scalar(raw, style, &tag)?));
            }
            if style == ScalarStyle::Plain
                && (is_dotless_exponent(&raw) || is_leading_zero_non_octal(&raw))
            {
                return Ok(YamlOwned::Value(ScalarOwned::String(raw)));
            }
            match ScalarOwned::parse_from_cow_and_metadata(Cow::Borrowed(&raw), style, None) {
                Some(scalar) => YamlOwned::Value(scalar),
                None => YamlOwned::BadValue,
            }
        }
        YamlOwned::Sequence(xs) => YamlOwned::Sequence(
            xs.into_iter()
                .map(resolve_yaml_node)
                .collect::<Result<_, _>>()?,
        ),
        YamlOwned::Mapping(m) => resolve_mapping(m)?,
        // The loader wraps a list or mapping whose tag is not a core tag; `YamlGuard` lets only
        // the non-specific `!` through, which the YAML 1.1 loader read as no tag at all.
        YamlOwned::Tagged(_, inner) => resolve_yaml_node(*inner)?,
        other => other,
    })
}

/// The deepest nesting of sequences and mappings written in a file. The loader, `yaml_to_str`
/// and drop recurse once a level, and saphyr's own `Parser::load` recurses too, so a file of
/// `- - - ...` 200,000 levels deep overflowed the stack and aborted the whole import.
const MAX_NEST_DEPTH: usize = 492;

/// The deepest value a document may build. Only aliases nest a value deeper than
/// `MAX_NEST_DEPTH`: `- &a1 {? *a0 : 0}` repeated adds a level a line for a few bytes.
const MAX_VALUE_DEPTH: usize = 1000;

/// How much one document's aliases may copy, in nodes plus scalar bytes. The loader copies an
/// aliased value at each use. saphyr's own alias budget counts a mapping key as one node however
/// large it is, so aliases fanned out through keys (`? [*a, *a, ...] : 0`) passed it and took
/// gigabytes; this count walks keys too, so a few hundred bytes cannot expand without bound.
/// Copying a mapping hashes each key again, and a key can hold a mapping with keys of its own,
/// so each key adds its size once more to the copy cost (`- &c1 {? *c0 : 0}` repeated 900
/// times cost seconds before this count).
const MAX_ALIAS_COPIES: usize = 750_000;

/// One open sequence or mapping while the guard walks the events.
struct OpenNode {
    anchor: usize,
    /// Nodes plus scalar bytes.
    size: usize,
    /// What copying the node costs: its size plus, per mapping key inside it, the key's size.
    cost: usize,
    height: usize,
    /// A mapping whose next child is a key.
    key_next: Option<bool>,
    /// A mapping whose last key was the merge key `<<`, so its next child is merged.
    merge_next: bool,
    /// A mapping that holds a merge key.
    has_merge: bool,
}

/// Limits checked on each parser event before the loader sees it: one document only, nesting
/// depth, value depth through aliases, total alias copies, and an alias inside the node of its
/// own anchor, which saphyr would load as null.
#[derive(Default)]
struct YamlGuard {
    open: Vec<OpenNode>,
    /// Per anchor: size, copy cost, height, and whether it is a plain `<<` (its alias used as a
    /// key is a merge key too).
    anchors: std::collections::HashMap<usize, (usize, usize, usize, bool)>,
    copies: usize,
    /// A document has started. The loader builds each document in full, and the alias budget is
    /// per document, so a second document is refused at its start, before it is built.
    in_document: bool,
}

/// `at line L, column C` for a parser position, as the YAML 1.1 loader wrote it.
fn at(mark: saphyr_parser::Marker) -> String {
    format!("at line {}, column {}", mark.line(), mark.col() + 1)
}

impl YamlGuard {
    /// Count a finished node into its parent. `merge_key`: the node is a plain `<<` scalar.
    fn close(
        &mut self,
        anchor: usize,
        size: usize,
        cost: usize,
        height: usize,
        merge_key: bool,
    ) -> Result<(), String> {
        if anchor > 0 {
            self.anchors.insert(anchor, (size, cost, height, merge_key));
        }
        let Some(parent) = self.open.last_mut() else {
            return Ok(());
        };
        let mut merged = 0;
        match parent.key_next {
            Some(true) if merge_key => {
                if parent.has_merge {
                    return Err(
                        "a mapping holds more than one merge key `<<`; list the mappings in one: `<<: [*a, *b]`"
                            .into(),
                    );
                }
                parent.has_merge = true;
                parent.merge_next = true;
            }
            Some(false) if parent.merge_next => {
                // merging moves the value's pairs into the mapping and hashes each key again
                parent.merge_next = false;
                merged = cost;
            }
            _ => {}
        }
        let rehash = match parent.key_next {
            Some(true) => size,
            _ => 0,
        };
        parent.key_next = parent.key_next.map(|k| !k);
        parent.size = parent.size.saturating_add(size);
        parent.cost = parent.cost.saturating_add(cost).saturating_add(rehash);
        parent.height = parent.height.max(height + 1);
        if merged > 0 {
            self.charge(merged)?;
        }
        Ok(())
    }

    /// Add to the copies made from the document, refusing it past the budget.
    fn charge(&mut self, cost: usize) -> Result<(), String> {
        self.copies = self.copies.saturating_add(cost);
        if self.copies > MAX_ALIAS_COPIES {
            return Err(format!(
                "YAML document expands to too many nodes (its aliases copy more than {MAX_ALIAS_COPIES} nodes and scalar bytes)"
            ));
        }
        Ok(())
    }

    fn check(
        &mut self,
        ev: &saphyr_parser::Event<'_>,
        span: saphyr_parser::Span,
    ) -> Result<(), String> {
        use saphyr_parser::Event;
        let depth_error = || "maximum recursion depth exceeded".to_string();
        let unknown_tag = |tag: &Tag| {
            format!(
                "could not determine a constructor for the tag '{}' {}",
                tag_name(tag),
                at(span.start)
            )
        };
        match ev {
            Event::Scalar(v, style, anchor, tag) => {
                if let Some(tag) = tag
                    && !tag_fits(tag, &["str", "int", "float", "bool", "null"])
                {
                    return Err(unknown_tag(tag));
                }
                let merge_key = v == "<<" && *style == ScalarStyle::Plain && tag.is_none();
                self.close(*anchor, 1 + v.len(), 1 + v.len(), 0, merge_key)?;
            }
            Event::SequenceStart(anchor, tag) | Event::MappingStart(anchor, tag) => {
                let mapping = matches!(ev, Event::MappingStart(..));
                if let Some(tag) = tag
                    && !tag_fits(tag, &[if mapping { "map" } else { "seq" }])
                {
                    return Err(unknown_tag(tag));
                }
                if self.open.len() == MAX_NEST_DEPTH {
                    return Err(depth_error());
                }
                self.open.push(OpenNode {
                    anchor: *anchor,
                    size: 1,
                    cost: 1,
                    height: 0,
                    key_next: mapping.then_some(true),
                    merge_next: false,
                    has_merge: false,
                });
            }
            Event::SequenceEnd | Event::MappingEnd => {
                if let Some(n) = self.open.pop() {
                    self.close(n.anchor, n.size, n.cost, n.height, false)?;
                }
            }
            Event::Alias(id) => {
                // The parser refuses an anchor name it has not seen; one it has seen but not
                // finished is an alias inside the node of its own anchor.
                let Some(&(size, cost, height, merge_key)) = self.anchors.get(id) else {
                    return Err(saphyr_parser::ScanError::new_str(
                        span.start,
                        "found an alias inside the node of its own anchor",
                    )
                    .to_string());
                };
                self.charge(cost)?;
                if self.open.len() + height >= MAX_VALUE_DEPTH {
                    return Err(depth_error());
                }
                self.close(0, size, cost, height, merge_key)?;
            }
            Event::DocumentStart(_) => {
                if self.in_document {
                    return Err(format!(
                        "expected a single document in the stream but found another document {}",
                        at(span.start)
                    ));
                }
                self.in_document = true;
            }
            _ => {}
        }
        Ok(())
    }
}

/// Load a single YAML 1.2 document; an empty document returns `ScalarOwned::Null`.
/// Keeps dotless-exponent and leading-zero non-octal plain scalars as strings so unquoted git SHAs
/// stay byte-identical to YAML 1.1 imports. Events go through `YamlGuard` one at a time (the
/// parser's iterator is not recursive, `Parser::load` is).
pub(crate) fn load_yaml_single(text: &str) -> Result<YamlOwned, String> {
    let parser = Parser::new(BufferedInput::new(text.chars()));
    let mut loader: YamlLoader<'_, YamlOwned> = YamlLoader::default();
    loader.early_parse(false);
    loader.allow_duplicate_keys(true);
    loader.alias_limit(MAX_ALIAS_COPIES);
    let mut guard = YamlGuard::default();
    for next in parser {
        let (ev, span) = next.map_err(|e| e.to_string())?;
        guard.check(&ev, span)?;
        saphyr_parser::SpannedEventReceiver::on_event(&mut loader, ev, span);
    }
    if let Some(e) = loader.error() {
        return Err(e.to_string());
    }
    // YamlGuard refuses a second document at its start, so there is at most one.
    Ok(match loader.into_documents().pop() {
        Some(YamlOwned::BadValue) | None => YamlOwned::Value(ScalarOwned::Null),
        Some(doc) => resolve_yaml_node(doc)?,
    })
}

/// A float as Python `repr` prints it, as the YAML 1.1 import printed it: the shortest digits
/// that read back to the same float, in fixed notation when the decimal point falls 4 places
/// before the first digit up to 16 places after it, else `d.ddde+XX` with at least two exponent
/// digits (`1e-07`, `1e+20`, `1.2345678901234568e+16`, `0.5`, `1500.0`).
fn format_yaml_float(x: f64) -> String {
    if x.is_nan() {
        return "nan".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf" } else { "-inf" }.into();
    }
    let sign = if x.is_sign_negative() { "-" } else { "" };
    if x == 0.0 {
        return format!("{sign}0.0");
    }
    // `{:e}` gives how many digits read back to the same float; when two strings of that length
    // do, it can give the farther one (`1059438285926254.3`), so the digits are then rounded
    // from the exact value, as Python picks the nearest
    let shortest = format!("{:e}", x.abs());
    let len = shortest
        .split('e')
        .next()
        .map_or(1, |m| m.replace('.', "").len());
    let sci = format!("{:.*e}", len - 1, x.abs());
    let (mantissa, exp) = sci.split_once('e').expect("LowerExp writes an exponent");
    let exp: i32 = exp.parse().expect("LowerExp exponent is an integer");
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let point = exp + 1; // digits before the decimal point
    if !(-3..=16).contains(&point) {
        let e_sign = if exp < 0 { '-' } else { '+' };
        return format!("{sign}{mantissa}e{e_sign}{:02}", exp.abs());
    }
    let n = digits.len() as i32;
    if point <= 0 {
        format!("{sign}0.{}{digits}", "0".repeat((-point) as usize))
    } else if point >= n {
        format!("{sign}{digits}{}.0", "0".repeat((point - n) as usize))
    } else {
        let (int, frac) = digits.split_at(point as usize);
        format!("{sign}{int}.{frac}")
    }
}

fn quote_py_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    let use_double = s.contains('\'') && !s.contains('"');
    let q = if use_double { '"' } else { '\'' };
    out.push(q);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == q => {
                out.push('\\');
                out.push(q);
            }
            c => out.push(c),
        }
    }
    out.push(q);
    out
}

fn yaml_repr(v: &YamlOwned) -> String {
    match v {
        YamlOwned::Value(ScalarOwned::String(s)) => quote_py_str(s),
        // `big_int`: a number, printed bare
        YamlOwned::Tagged(tag, inner) if core_kind(tag) == Some("int") => yaml_to_str(inner),
        YamlOwned::Tagged(_, inner) => yaml_repr(inner),
        other => yaml_to_str(other),
    }
}

/// Render a YAML node as text (matching Python `str(v)` so imported bodies stay byte-identical).
pub(crate) fn yaml_to_str(v: &YamlOwned) -> String {
    match v {
        YamlOwned::Value(ScalarOwned::Null) | YamlOwned::BadValue | YamlOwned::Alias(_) => {
            "None".into()
        }
        YamlOwned::Value(ScalarOwned::Boolean(true)) => "True".into(),
        YamlOwned::Value(ScalarOwned::Boolean(false)) => "False".into(),
        YamlOwned::Value(ScalarOwned::Integer(i)) => i.to_string(),
        YamlOwned::Value(ScalarOwned::FloatingPoint(f)) => format_yaml_float(f.into_inner()),
        YamlOwned::Value(ScalarOwned::String(s)) => s.clone(),
        YamlOwned::Representation(s, _, _) => s.clone(),
        YamlOwned::Tagged(_, inner) => yaml_to_str(inner),
        YamlOwned::Sequence(xs) => format!(
            "[{}]",
            xs.iter().map(yaml_repr).collect::<Vec<_>>().join(", ")
        ),
        YamlOwned::Mapping(m) => format!(
            "{{{}}}",
            m.iter()
                .map(|(k, val)| format!("{}: {}", yaml_repr(k), yaml_repr(val)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn yaml_truthy(v: &YamlOwned) -> bool {
    match v {
        YamlOwned::Value(ScalarOwned::Null) | YamlOwned::BadValue | YamlOwned::Alias(_) => false,
        YamlOwned::Value(ScalarOwned::Boolean(b)) => *b,
        YamlOwned::Value(ScalarOwned::Integer(i)) => *i != 0,
        YamlOwned::Value(ScalarOwned::FloatingPoint(f)) => f.into_inner() != 0.0,
        YamlOwned::Value(ScalarOwned::String(s)) => !s.is_empty(),
        YamlOwned::Representation(s, _, _) => !s.is_empty(),
        YamlOwned::Sequence(xs) => !xs.is_empty(),
        YamlOwned::Mapping(m) => !m.is_empty(),
        YamlOwned::Tagged(_, inner) => yaml_truthy(inner),
    }
}

fn map_get<'a>(m: &'a MappingOwned, key: &str) -> Option<&'a YamlOwned> {
    m.get(&YamlOwned::Value(ScalarOwned::String(key.to_string())))
}

/// `str(data.get(key) or fallback)`.
fn get_str_or(data: &MappingOwned, key: &str, fallback: &str) -> String {
    match map_get(data, key) {
        Some(v) if yaml_truthy(v) => yaml_to_str(v),
        _ => fallback.to_string(),
    }
}

/// A YAML scalar: string, number, bool or null.
fn is_scalar(v: &YamlOwned) -> bool {
    match v {
        YamlOwned::Value(_) => true,
        YamlOwned::Tagged(_, inner) => is_scalar(inner),
        _ => false,
    }
}

fn is_null(v: &YamlOwned) -> bool {
    match v {
        YamlOwned::Value(ScalarOwned::Null) | YamlOwned::BadValue => true,
        YamlOwned::Tagged(_, inner) => is_null(inner),
        _ => false,
    }
}

fn format_section(heading: &str, value: Option<&YamlOwned>) -> String {
    let Some(value) = value.filter(|v| yaml_truthy(v)) else {
        return String::new();
    };
    if let YamlOwned::Sequence(items) = value {
        let mut lines: Vec<String> = Vec::new();
        for x in items.iter().filter(|x| !is_null(x)) {
            let text = match x {
                // `- fixed X (tests: 14 passed)` loads as a one-key mapping: keep the line as written
                YamlOwned::Mapping(d)
                    if d.len() == 1
                        && d.front()
                            .is_some_and(|(k, v)| !is_null(k) && is_scalar(k) && is_scalar(v)) =>
                {
                    let (k, v) = d.front().expect("len == 1");
                    let v_text = if is_null(v) {
                        String::new()
                    } else {
                        format!(" {}", yaml_to_str(v))
                    };
                    format!("{}:{v_text}", yaml_to_str(k))
                }
                x => yaml_to_str(x),
            };
            if !text.trim().is_empty() {
                lines.push(format!("- {text}"));
            }
        }
        if lines.is_empty() {
            return String::new();
        }
        return format!("{heading}:\n{}", lines.join("\n"));
    }
    let text = yaml_to_str(value);
    let text = text.trim();
    if text.is_empty() {
        return String::new();
    }
    format!("{heading}:\n{text}")
}

/// Expand leading `~` using `HOME`, resolve relative paths against cwd, canonicalize the longest
/// existing prefix, and normalize `.` / `..` on any nonexistent tail.
fn resolve_path(raw: &str) -> Result<PathBuf, SmError> {
    let expanded = if raw == "~" || raw.starts_with("~/") {
        let home = std::env::var("HOME")
            .ok()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| SmError::runtime("Can't determine home directory"))?;
        if raw == "~" {
            PathBuf::from(home)
        } else {
            PathBuf::from(home).join(&raw[2..])
        }
    } else {
        PathBuf::from(raw)
    };
    let abs = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .map_err(|e| SmError::from_io(&e, None))?
            .join(expanded)
    };
    let mut normalized = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    // Canonicalize the longest existing prefix so symlinks like /var -> /private/var resolve.
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = normalized.as_path();
    loop {
        if let Ok(canon) = std::fs::canonicalize(cur) {
            let mut out = canon;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return Ok(out);
        }
        let Some(name) = cur.file_name() else {
            return Ok(normalized);
        };
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            return Ok(normalized);
        };
        cur = parent;
    }
}

fn path_mtime(p: &Path) -> Result<f64, SmError> {
    let md = std::fs::metadata(p).map_err(|e| SmError::from_io(&e, Some(p)))?;
    Ok(md.mtime() as f64 + md.mtime_nsec() as f64 * 1e-9)
}

fn path_to_string(p: &Path) -> String {
    String::from_utf8_lossy(p.as_os_str().as_bytes()).into_owned()
}

/// The folder above the first `docs` part of the resolved path (doctor calls it on an
/// unresolved path).
pub fn infer_tasklog_repo(path: &str) -> Result<String, SmError> {
    let resolved = resolve_path(path)?;
    let parts: Vec<String> = resolved
        .components()
        .map(|c| String::from_utf8_lossy(c.as_os_str().as_bytes()).into_owned())
        .collect();
    if let Some(idx) = parts.iter().position(|p| p == "docs")
        && idx > 0
    {
        return Ok(parts[idx - 1].clone());
    }
    Ok("unassigned".into())
}

/// `parse_tasklog_file(path)`.
pub fn parse_tasklog_file(path: &str) -> Result<Item, SmError> {
    let p = resolve_path(path)?;
    let p_str = path_to_string(&p);
    let text = read_utf8_strict(&p)?;
    let data = match load_yaml_single(&text) {
        Ok(v) => v,
        Err(msg) => {
            let msg = msg.split_whitespace().collect::<Vec<_>>().join(" ");
            return Err(SmError::value(format!("Malformed YAML: {msg}")));
        }
    };
    let YamlOwned::Mapping(data) = data else {
        return Err(SmError::type_(
            "the file is not a YAML mapping of task log fields (id, title, results)",
        ));
    };

    let stem = p
        .file_stem()
        .map(|s| String::from_utf8_lossy(s.as_bytes()).into_owned())
        .unwrap_or_default();
    let task_id = get_str_or(&data, "id", &stem).trim().to_string();
    let title = get_str_or(&data, "title", &task_id).trim().to_string();
    let raw_repo = get_str_or(&data, "repo", "");
    let repo = match raw_repo.trim() {
        "" => infer_tasklog_repo(&p_str)?,
        r => r.to_string(),
    };
    let mut tags_str = get_str_or(&data, "state", "").trim().to_string();
    let raw_as_of = get_str_or(&data, "as_of", "").trim().to_string();
    let raw_as_of = yaml11_timestamp(&raw_as_of).unwrap_or(raw_as_of);
    let as_of = match validate_as_of(Some(&raw_as_of), false, false) {
        Ok(v) => v,
        Err(e) if e.is(Base::Value) => {
            let v = epoch_to_as_of(path_mtime(&p)?)?;
            tags_str = append_tag(Some(&tags_str), "as_of:mtime");
            v
        }
        Err(e) => return Err(e),
    };
    check_stored_as_of(&as_of)?;

    let sections = [
        format_section("Results", map_get(&data, "results")),
        format_section("Directions", map_get(&data, "directions")),
        format_section("Open", map_get(&data, "open")),
        format_section("Next", map_get(&data, "next")),
    ];
    let joined = sections
        .iter()
        .filter(|s| !s.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n\n");
    let body = match joined.trim() {
        "" => title.clone(),
        b => b.to_string(),
    };

    let commits: Vec<String> = match map_get(&data, "commits").filter(|v| yaml_truthy(v)) {
        None => Vec::new(),
        Some(v) => {
            // one scalar, a string or a number (a short commit id of digits loads as an int),
            // is one commit id: the list of one, never one id per character
            let ids: Vec<&YamlOwned> = match v {
                YamlOwned::Value(
                    ScalarOwned::String(_)
                    | ScalarOwned::Integer(_)
                    | ScalarOwned::FloatingPoint(_),
                ) => vec![v],
                // `big_int`
                YamlOwned::Tagged(_, inner) if is_scalar(inner) => vec![v],
                YamlOwned::Sequence(xs) => xs.iter().collect(),
                YamlOwned::Mapping(m) => m.keys().collect(),
                YamlOwned::Value(ScalarOwned::Boolean(_)) => {
                    return Err(SmError::type_("'bool' object is not iterable"));
                }
                _ => return Err(SmError::type_("commits value is not iterable")),
            };
            let mut out = Vec::new();
            for c in ids.into_iter().filter(|c| yaml_truthy(c)) {
                let text = yaml_to_str(c);
                let t = text.trim();
                if !t.is_empty() {
                    out.push(t.to_string());
                }
            }
            out
        }
    };
    let continues = get_str_or(&data, "continues", "");
    let superseded_by = match map_get(&data, "superseded_by") {
        Some(raw) if !is_null(raw) => {
            let s = yaml_to_str(raw);
            let s = s.trim();
            if ["", "null", "none"].contains(&s.to_lowercase().as_str()) {
                None
            } else {
                Some(s.to_string())
            }
        }
        _ => None,
    };
    if let Some(sup) = &superseded_by {
        let clean = sup.strip_prefix("task:").unwrap_or(sup);
        tags_str = append_tag(Some(&tags_str), &format!("superseded_by:{clean}"));
    }
    let refs = merge_refs(&[
        Some(RefsArg::List(vec![task_id.clone()])),
        Some(RefsArg::List(commits.clone())),
        Some(RefsArg::List(
            if !continues.is_empty() && continues != "null" {
                vec![continues]
            } else {
                Vec::new()
            },
        )),
        Some(RefsArg::List(superseded_by.iter().cloned().collect())),
        Some(RefsArg::List(extract_refs(Some(&format!(
            "{title}\n{body}"
        ))))),
    ]);

    let (tag, evidence) = if commits.is_empty() {
        ("derived", p_str)
    } else {
        ("executed", commits.join(", "))
    };

    let id = new_item_id(None);
    Ok(Item {
        refs,
        tags: tags_str,
        source: format!("task:{task_id}"),
        evidence,
        as_of,
        superseded_by,
        ..Item::bare(&id, &repo, "task", &title, &body, tag)
    }
    .post_init())
}

fn collect_yaml_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), SmError> {
    let entries = std::fs::read_dir(dir).map_err(|e| SmError::from_io(&e, Some(dir)))?;
    for entry in entries {
        let entry = entry.map_err(|e| SmError::from_io(&e, Some(dir)))?;
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            collect_yaml_files(&path, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("yaml") {
            out.push(path);
        }
    }
    Ok(())
}

/// `load_tasklogs(path)`: each file with its item; a file the parser refuses stops the import of
/// that one file, and in a folder only skips that file.
pub fn load_tasklogs(path: &str) -> Result<PathScan, SmError> {
    let p = resolve_path(path)?;
    let p_str = path_to_string(&p);
    if p.is_file() {
        let item = parse_tasklog_file(&p_str).map_err(|e| file_error(&p_str, e))?;
        return Ok((vec![(p, item)], Vec::new()));
    }
    if p.is_dir() {
        let mut found = Vec::new();
        collect_yaml_files(&p, &mut found)?;
        return Ok(parse_each_paths(sorted_pathbufs(found), |f| {
            parse_tasklog_file(&path_to_string(f))
        }));
    }
    Err(SmError::new(
        Base::Os,
        "FileNotFoundError",
        format!("Tasklog path not found: {p_str}"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(dir: &std::path::Path, rel: &str, data: &[u8]) -> String {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, data).unwrap();
        p.to_str().unwrap().to_string()
    }

    #[test]
    fn tasklog_parser() {
        let d = tempfile::tempdir_in(crate::sources::TEST_TMP).unwrap();
        let tl = "anvil/docs/tasklog/2026-10-25";
        write(d.path(), &format!("{tl}/010203-abcdef12-sample-task-9999.yaml"),
            b"id: 20261025-010203-abcdef12-sample-task-9999\ntitle: Sample task for R5\nstate: done\nrepo: anvil\n\
              as_of: 2026-10-25T10:30:00+00:00\ncommits:\n  - a1b2c3d\nresults:\n  - Shipped R5 fix in src/simple_memory/cli.py\n\
              open:\n  - Follow up on D9\nnext: Run acceptance suite\n");
        write(d.path(), &format!("{tl}/020304-bcdef123-no-commits-8888.yaml"),
            b"id: 20261025-020304-bcdef123-no-commits-8888\ntitle: Investigation without commits\nstate: done\nrepo: anvil\n\
              as_of: not-an-iso-date\nsuperseded_by: 20261025-010203-abcdef12-sample-task-9999\nresults:\n  - Checked logs\n");
        let items: Vec<Item> = load_tasklogs(d.path().join("anvil/docs/tasklog").to_str().unwrap())
            .unwrap()
            .0
            .into_iter()
            .map(|(_, it)| it)
            .collect();
        assert_eq!(items.len(), 2);
        let it = &items[0];
        assert_eq!(
            (
                it.repo.as_str(),
                it.kind.as_str(),
                it.tag.as_str(),
                it.evidence.as_str()
            ),
            ("anvil", "task", "executed", "a1b2c3d")
        );
        assert_eq!(it.source, "task:20261025-010203-abcdef12-sample-task-9999");
        assert_eq!(
            it.as_of,
            crate::core::item::validate_as_of(Some("2026-10-25T10:30:00+00:00"), false, false)
                .unwrap()
        );
        assert_eq!(
            it.body,
            "Results:\n- Shipped R5 fix in src/simple_memory/cli.py\n\nOpen:\n- Follow up on D9\n\nNext:\nRun acceptance suite"
        );
        for r in [
            "20261025-010203-abcdef12-sample-task-9999",
            "a1b2c3d",
            "R5",
            "D9",
        ] {
            assert!(it.refs.split(' ').any(|x| x == r), "{r} in {}", it.refs);
        }
        let it2 = &items[1];
        assert_eq!(it2.tag, "derived");
        assert_eq!(
            it2.tags,
            "done, as_of:mtime, superseded_by:20261025-010203-abcdef12-sample-task-9999"
        );
        assert_eq!(
            it2.superseded_by.as_deref(),
            Some("20261025-010203-abcdef12-sample-task-9999")
        );

        let bad = write(d.path(), "malformed.yaml", b"title: [unclosed\n  bad: :\n");
        let e = load_tasklogs(&bad).unwrap_err();
        assert!(e.is(Base::Value));
        assert!(
            e.msg.starts_with(&format!("{bad}: Malformed YAML: ")),
            "{}",
            e.msg
        );
        assert!(
            !e.msg.contains('\n'),
            "the YAML message is folded onto one line"
        );
    }

    #[test]
    fn a_folder_skips_each_file_the_parser_refuses_and_keeps_the_rest() {
        let d = tempfile::tempdir_in(crate::sources::TEST_TMP).unwrap();
        let tab = write(d.path(), "t/a.yaml", b"id: a\nresults:\n\t- x\n");
        write(d.path(), "t/b.yaml", b"id: b\nresults:\n  - y\n");
        let list = write(d.path(), "t/c.yaml", b"- a list\n");
        let shut = write(d.path(), "t/d.yaml", b"id: d\n");
        std::fs::set_permissions(&shut, std::os::unix::fs::PermissionsExt::from_mode(0o000))
            .unwrap();
        let (files, skipped) = load_tasklogs(d.path().join("t").to_str().unwrap()).unwrap();
        let sources: Vec<&str> = files.iter().map(|(_, it)| it.source.as_str()).collect();
        assert_eq!(sources, ["task:b"]);
        assert_eq!(skipped.len(), 3);
        assert!(
            skipped[0].starts_with(&format!("{tab}: Malformed YAML: ")),
            "{}",
            skipped[0]
        );
        assert_eq!(
            skipped[1],
            format!(
                "{list}: the file is not a YAML mapping of task log fields (id, title, results)"
            )
        );
        assert_eq!(
            skipped[2],
            format!("{shut}: [Errno 13] Permission denied: '{shut}'")
        );
        let single_err = load_tasklogs(&tab).unwrap_err().python_text();
        assert!(
            single_err.starts_with(&format!("ValueError: {tab}: Malformed YAML: ")),
            "one file the parser refuses stops its import: {single_err}"
        );
    }

    #[test]
    fn repo_and_fallbacks_from_the_path() {
        let d = tempfile::tempdir_in(crate::sources::TEST_TMP).unwrap();
        let p = write(
            d.path(),
            "proj/docs/tasklog/t-1.yaml",
            b"results: [one, '', null, 0, two]\n",
        );
        let it = parse_tasklog_file(&p).unwrap();
        assert_eq!(
            (it.repo.as_str(), it.title.as_str(), it.source.as_str()),
            ("proj", "t-1", "task:t-1")
        );
        assert_eq!(it.body, "Results:\n- one\n- 0\n- two");
        assert_eq!(it.evidence, p);
        assert_eq!(infer_tasklog_repo("/docs/x").unwrap(), "/");
        assert_eq!(infer_tasklog_repo("/a/b/x").unwrap(), "unassigned");
    }

    #[test]
    fn commits_iterate_as_python_iterates() {
        let d = tempfile::tempdir_in(crate::sources::TEST_TMP).unwrap();
        let it = parse_tasklog_file(&write(
            d.path(),
            "a.yaml",
            b"id: a\ncommits: abc\nsuperseded_by: false\n",
        ))
        .unwrap();
        assert_eq!(
            (it.evidence.as_str(), it.tag.as_str()),
            ("abc", "executed"),
            "a commits value that is one scalar, a string or a number, is one commit id, stored as \
             the one-item list of that value is stored"
        );
        assert_eq!(it.superseded_by.as_deref(), Some("False"));
        assert_eq!(it.tags, "as_of:mtime, superseded_by:False");
        let it = parse_tasklog_file(&write(
            d.path(),
            "b.yaml",
            b"id: b\ncommits: {x1: 1, 0: 2}\nsuperseded_by: 'task:t-9'\n",
        ))
        .unwrap();
        assert_eq!(it.evidence, "x1");
        assert_eq!(it.tags, "as_of:mtime, superseded_by:t-9");
        assert_eq!(it.superseded_by.as_deref(), Some("task:t-9"));
        let it = parse_tasklog_file(&write(
            d.path(),
            "c.yaml",
            b"id: c\nsuperseded_by: ' None '\ncontinues: 'null'\n",
        ))
        .unwrap();
        assert_eq!((it.superseded_by.clone(), it.refs.as_str()), (None, "c"));
        let it = parse_tasklog_file(&write(
            d.path(),
            "z.yaml",
            b"id: z\ncommits: [0, '', ' ab1 ', null, 7]\n",
        ))
        .unwrap();
        assert_eq!(
            it.evidence, "ab1, 7",
            "a falsy commit is skipped before str()"
        );
        let it = parse_tasklog_file(&write(d.path(), "d.yaml", b"id: d\ncommits: 5\n")).unwrap();
        assert_eq!(
            (it.evidence.as_str(), it.tag.as_str(), it.refs.as_str()),
            ("5", "executed", "d 5"),
            "a number is one commit id"
        );
        let it =
            parse_tasklog_file(&write(d.path(), "f.yaml", b"id: f\ncommits: 1.5e+3\n")).unwrap();
        assert_eq!(
            it.evidence, "1500.0",
            "a float is one commit id, as str() gives it"
        );
        let it = parse_tasklog_file(&write(d.path(), "g.yaml", b"id: g\ncommits: 1e10\n")).unwrap();
        assert_eq!(
            it.evidence, "1e10",
            "dotless exponent plain scalars stay strings so unquoted hex git SHAs are not turned into floats"
        );
        let it = parse_tasklog_file(&write(
            d.path(),
            "sha.yaml",
            b"id: sha\ncommits:\n  - 408002e1\n  - 6e421836\n  - 08047812\n",
        ))
        .unwrap();
        assert_eq!(it.evidence, "408002e1, 6e421836, 08047812");
        let w = write(d.path(), "w.yaml", b"id: w\ncommits: '  '\n");
        let it = parse_tasklog_file(&w).unwrap();
        assert_eq!(
            (it.evidence.as_str(), it.tag.as_str()),
            (w.as_str(), "derived"),
            "a blank string is no commits"
        );
        let e =
            parse_tasklog_file(&write(d.path(), "e.yaml", b"id: e\ncommits: true\n")).unwrap_err();
        assert_eq!(e.python_text(), "TypeError: 'bool' object is not iterable");
    }

    #[test]
    fn errors_keep_their_python_class() {
        let d = tempfile::tempdir_in(crate::sources::TEST_TMP).unwrap();
        let m = write(d.path(), "m.yaml", b"id: m\nas_of: 2026-13-01\n");
        let it = parse_tasklog_file(&m).unwrap();
        assert_eq!(
            it.tags, "as_of:mtime",
            "YAML 1.2 reads an invalid date as a string and validate_as_of falls back to mtime"
        );
        let e = parse_tasklog_file(&write(
            d.path(),
            "o.yaml",
            b"id: o\nas_of: '9999-12-31T23:00:00-05:00'\n",
        ))
        .unwrap_err();
        assert_eq!(
            e.python_text(),
            "OverflowError: date value out of range",
            "only a ValueError falls back to the mtime"
        );
        let e = parse_tasklog_file(&write(d.path(), "u.yaml", b"id: u\ntitle: \xff\xfe\n"))
            .unwrap_err();
        assert_eq!(
            e.python_text(),
            "UnicodeDecodeError: 'utf-8' codec can't decode byte 0xff in position 13: invalid start byte"
        );
        for (name, text) in [("l.yaml", "- a\n"), ("n.yaml", ""), ("s.yaml", "text\n")] {
            let e = parse_tasklog_file(&write(d.path(), name, text.as_bytes())).unwrap_err();
            assert_eq!(
                e.python_text(),
                "TypeError: the file is not a YAML mapping of task log fields (id, title, results)"
            );
        }
        let gone = d.path().join("gone");
        let gs = gone.to_str().unwrap();
        assert_eq!(
            load_tasklogs(gs).unwrap_err().python_text(),
            format!("FileNotFoundError: Tasklog path not found: {gs}")
        );
    }

    #[test]
    fn crlf_and_datetime_values() {
        let d = tempfile::tempdir_in(crate::sources::TEST_TMP).unwrap();
        let it = parse_tasklog_file(&write(
            d.path(),
            "c.yaml",
            b"id: c\r\nas_of: 2026-10-25 10:30:00\r\nnext: [2026-10-25]\r\n",
        ))
        .unwrap();
        assert_eq!(
            it.as_of,
            crate::core::item::validate_as_of(Some("2026-10-25 10:30:00"), false, false).unwrap(),
            "a naive datetime is read in local time"
        );
        assert_eq!(it.body, "Next:\n- 2026-10-25");
    }

    #[test]
    fn format_section_values() {
        let y = |text: &str| load_yaml_single(text).unwrap();
        let s = |text: &str| format_section("H", Some(&y(text)));
        assert_eq!(s("null"), "");
        assert_eq!(s("'  '"), "");
        assert_eq!(s("0"), "");
        assert_eq!(s("-0.0"), "");
        assert_eq!(s("true"), "H:\nTrue");
        assert_eq!(s("[null, ' ']"), "");
        assert_eq!(s("[['x'], false, 1.5]"), "H:\n- ['x']\n- False\n- 1.5");
        assert_eq!(s("{a: 1}"), "H:\n{'a': 1}");
        assert_eq!(
            s(
                "- fixed X (tests: 14 passed)\n- tests: 14\n- blocked on:\n- k: [v]\n- null: v\n- {a: '1', b: '2'}\n"
            ),
            "H:\n- fixed X (tests: 14 passed)\n- tests: 14\n- blocked on:\n- {'k': ['v']}\n\
             - {None: 'v'}\n- {'a': '1', 'b': '2'}",
            "a list item that is a one-key mapping of two scalars reads as its line"
        );
    }

    #[test]
    fn a_second_document_is_refused_at_its_start() {
        let e = load_yaml_single("id: a\n---\nid: b\n").unwrap_err();
        assert_eq!(
            e,
            "expected a single document in the stream but found another document at line 2, column 1"
        );
        let e = load_yaml_single("id: a\n...\n- &m [x, x]\n- *m\n").unwrap_err();
        assert_eq!(
            e,
            "expected a single document in the stream but found another document at line 3, column 1",
            "a bare document after `...` is a second document too"
        );
        // the guard stops at the second start event, before the loader sees anything of it
        let mut guard = YamlGuard::default();
        let mut refused_at = None;
        for (i, next) in
            Parser::new(BufferedInput::new("a: 1\n---\n- &m [x]\n- *m\n".chars())).enumerate()
        {
            let (ev, span) = next.unwrap();
            if guard.check(&ev, span).is_err() {
                refused_at = Some((i, ev));
                break;
            }
        }
        assert_eq!(
            refused_at,
            Some((7, saphyr_parser::Event::DocumentStart(true))),
            "StreamStart, DocumentStart, MappingStart, a, 1, MappingEnd, DocumentEnd, then the second start"
        );
        assert_eq!(
            load_yaml_single("id: a\n...\n").unwrap(),
            load_yaml_single("id: a\n").unwrap(),
            "an end marker with no document after it is one document"
        );
    }

    #[test]
    fn integers_past_64_bits_keep_every_digit() {
        let d = tempfile::tempdir_in(crate::sources::TEST_TMP).unwrap();
        let nines = "9".repeat(4300);
        let it = parse_tasklog_file(&write(
            d.path(),
            "big.yaml",
            format!(
                "id: 12345678901234567890\ntitle: {nines}\ncommits: [18446744073709551616, 7]\n\
                 results:\n  - -9223372036854775809\n  - 9223372036854775807\n"
            )
            .as_bytes(),
        ))
        .unwrap();
        assert_eq!(it.source, "task:12345678901234567890");
        assert_eq!(it.title, nines);
        assert_eq!(it.evidence, "18446744073709551616, 7");
        assert_eq!(
            it.body, "Results:\n- -9223372036854775809\n- 9223372036854775807",
            "one past i64::MIN stays text; i64::MAX is still a number"
        );
        assert_eq!(
            load_yaml_single("9223372036854775807").unwrap(),
            YamlOwned::Value(ScalarOwned::Integer(i64::MAX))
        );
        assert_eq!(
            load_yaml_single("12345678901234567890.5").unwrap(),
            YamlOwned::Value(ScalarOwned::FloatingPoint(12345678901234567890.5.into())),
            "a long number with a decimal point is still a float"
        );
    }

    #[test]
    fn integers_past_64_bits_print_bare_in_a_list_or_mapping() {
        // expected values: the 0.7.0 import (YAML 1.1 loader) of the same file
        let d = tempfile::tempdir_in(crate::sources::TEST_TMP).unwrap();
        let it = parse_tasklog_file(&write(
            d.path(),
            "i.yaml",
            b"id: 12345678901234567890\ntitle: [12345678901234567890]\nresults:\n  \
              - {a: 12345678901234567890, b: 5, 12345678901234567890: c}\n  \
              - [99999999999999999999, x, !!int 99999999999999999999]\n  \
              - 12345678901234567890: d\ncommits: 12345678901234567890\n",
        ))
        .unwrap();
        assert_eq!(it.source, "task:12345678901234567890");
        assert_eq!(it.title, "[12345678901234567890]");
        assert_eq!(
            it.body,
            "Results:\n- {'a': 12345678901234567890, 'b': 5, 12345678901234567890: 'c'}\n\
             - [99999999999999999999, 'x', 99999999999999999999]\n- 12345678901234567890: d"
        );
        assert_eq!(
            it.evidence, "12345678901234567890",
            "one number is one commit id"
        );
        assert_eq!(
            load_yaml_single(
                "['12345678901234567890', \"99999999999999999999\", !!str 99999999999999999999]"
            )
            .map(|v| yaml_to_str(&v))
            .unwrap(),
            "['12345678901234567890', '99999999999999999999', '99999999999999999999']",
            "quoted or `!!str` digits stay text"
        );
    }

    #[test]
    fn as_of_reads_every_yaml11_timestamp_form() {
        let d = tempfile::tempdir_in(crate::sources::TEST_TMP).unwrap();
        let iso = |s: &str| crate::core::item::validate_as_of(Some(s), false, false).unwrap();
        for (i, (written, same_as)) in [
            ("2026-10-25 10:30:00 +07:00", "2026-10-25T10:30:00+07:00"),
            ("2026-10-25t10:30:00", "2026-10-25T10:30:00"),
            ("2026-10-25T10:30:00Z", "2026-10-25T10:30:00+00:00"),
            ("2026-10-25 10:30:00 Z", "2026-10-25T10:30:00+00:00"),
            ("2026-10-25", "2026-10-25T00:00:00"),
            (
                "2026-10-25T10:30:00.5+07:00",
                "2026-10-25T10:30:00.500000+07:00",
            ),
            ("2026-1-5 1:30:00 -5", "2026-01-05T01:30:00-05:00"),
            (
                "2026-10-25\t\t10:30:00.1234567-03:30",
                "2026-10-25T10:30:00.123456-03:30",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let it = parse_tasklog_file(&write(
                d.path(),
                &format!("t{i}.yaml"),
                format!("id: t\nas_of: {written}\n").as_bytes(),
            ))
            .unwrap();
            assert_eq!(
                (it.as_of.as_str(), it.tags.as_str()),
                (iso(same_as).as_str(), ""),
                "{written}"
            );
        }
        let it = parse_tasklog_file(&write(
            d.path(),
            "body.yaml",
            b"id: t\nas_of: 2026-10-25T10:30:00Z\nresults:\n  - 2026-10-25 10:30:00 +07:00\n",
        ))
        .unwrap();
        assert_eq!(
            it.body, "Results:\n- 2026-10-25 10:30:00 +07:00",
            "a timestamp in the body stays as written"
        );
        for not_one in [
            "2026-10-25 10:30",
            "2026-10-25T10:30:00+7:5",
            "26-10-25",
            "2026-10-25x",
        ] {
            assert_eq!(yaml11_timestamp(not_one), None, "{not_one}");
        }
    }

    #[test]
    fn floats_print_as_python_repr() {
        // expected values: Python 3 repr() of each float
        for (x, py) in [
            (1.0e-7, "1e-07"),
            (1.0e+20, "1e+20"),
            (12345678901234567.0, "1.2345678901234568e+16"),
            (1e16, "1e+16"),
            (1e15, "1000000000000000.0"),
            (0.5, "0.5"),
            (1500.0, "1500.0"),
            (2.75, "2.75"),
            (-0.0001, "-0.0001"),
            (0.00001, "1e-05"),
            (1.5e-300, "1.5e-300"),
            (-2.5e+123, "-2.5e+123"),
            (0.1 + 0.2, "0.30000000000000004"),
            (123456.789, "123456.789"),
            (1059438285926254.2, "1059438285926254.2"),
            (-0.0, "-0.0"),
            (0.0, "0.0"),
            (f64::INFINITY, "inf"),
            (f64::NEG_INFINITY, "-inf"),
            (f64::NAN, "nan"),
        ] {
            assert_eq!(format_yaml_float(x), py, "{x:?}");
        }
        assert_eq!(
            format_section(
                "H",
                Some(&load_yaml_single("[1.0e-7, 1.0e+20, .5, 1.5e3]").unwrap())
            ),
            "H:\n- 1e-07\n- 1e+20\n- 0.5\n- 1500.0"
        );
    }

    #[test]
    fn a_tag_outside_the_core_schema_refuses_the_file() {
        assert_eq!(
            load_yaml_single("id: t\nresults:\n  - !foo bar\n").unwrap_err(),
            "could not determine a constructor for the tag '!foo' at line 3, column 5"
        );
        for (text, name) in [
            (
                "- !!python/name:os.system x",
                "tag:yaml.org,2002:python/name:os.system",
            ),
            ("- !!binary aGVsbG8=", "tag:yaml.org,2002:binary"),
            ("- !!timestamp 2026-10-25", "tag:yaml.org,2002:timestamp"),
            ("- !!set {a, b}", "tag:yaml.org,2002:set"),
            ("- !!omap [a: 1]", "tag:yaml.org,2002:omap"),
            ("- !foo [a]", "!foo"),
            ("- !!seq {a: 1}", "tag:yaml.org,2002:seq"),
            ("- !!map [a]", "tag:yaml.org,2002:map"),
            ("- !!merge x", "tag:yaml.org,2002:merge"),
        ] {
            assert_eq!(
                load_yaml_single(text).unwrap_err(),
                format!(
                    "could not determine a constructor for the tag '{name}' at line 1, column 3"
                ),
                "{text}"
            );
        }
        let d = tempfile::tempdir_in(crate::sources::TEST_TMP).unwrap();
        let p = write(
            d.path(),
            "py.yaml",
            b"id: t\nresults:\n  - !!python/name:os.system x\n",
        );
        let e = parse_tasklog_file(&p).unwrap_err();
        assert_eq!(
            e.python_text(),
            "ValueError: Malformed YAML: could not determine a constructor for the tag \
             'tag:yaml.org,2002:python/name:os.system' at line 3, column 5"
        );
    }

    #[test]
    fn a_core_tag_reads_its_value_or_refuses_it() {
        let y = |text: &str| format_section("H", Some(&load_yaml_single(text).unwrap()));
        assert_eq!(
            y(
                "[!!str 5, !!int 7, !!float 1, !!bool true, !!bool False, !!null ~, !!null , \
               !!map {a: 1}, !!seq [1], ! x, !!int 99999999999999999999, !!int 0x1f, !!str '']"
            ),
            "H:\n- 5\n- 7\n- 1.0\n- True\n- False\n- a: 1\n- [1]\n- x\n- 99999999999999999999\n- 31",
            "the two nulls and the empty string leave no line"
        );
        for (text, err) in [
            (
                "!!int abc",
                r#"could not read "abc" as tag:yaml.org,2002:int"#,
            ),
            (
                "!!int 1.5",
                r#"could not read "1.5" as tag:yaml.org,2002:int"#,
            ),
            (
                "!!bool yes",
                r#"could not read "yes" as tag:yaml.org,2002:bool"#,
            ),
            (
                "!!null 0",
                r#"could not read "0" as tag:yaml.org,2002:null"#,
            ),
            (
                "!!float abc",
                r#"could not read "abc" as tag:yaml.org,2002:float"#,
            ),
        ] {
            assert_eq!(load_yaml_single(text).unwrap_err(), err, "{text}");
        }
    }

    #[test]
    fn a_core_tag_written_verbatim_reads_as_the_core_tag() {
        // expected values: the 0.7.0 import (YAML 1.1 loader) of the same list
        let y = |text: &str| format_section("H", Some(&load_yaml_single(text).unwrap()));
        assert_eq!(
            y(
                "- !<tag:yaml.org,2002:int> 12\n- !<tag:yaml.org,2002:str> 12\n\
               - !<tag:yaml.org,2002:float> 1\n- !<tag:yaml.org,2002:bool> true\n\
               - !<tag:yaml.org,2002:null> ~\n- !<tag:yaml.org,2002:seq> [1, b]\n\
               - !<tag:yaml.org,2002:map> {a: 1, b: c}\n"
            ),
            "H:\n- 12\n- 12\n- 1.0\n- True\n- [1, 'b']\n- {'a': 1, 'b': 'c'}"
        );
        assert_eq!(
            load_yaml_single("[!<tag:yaml.org,2002:int> 12, !<tag:yaml.org,2002:str> 12]").unwrap(),
            load_yaml_single("[12, '12']").unwrap(),
            "the int is a number and the str is text"
        );
        for (text, err) in [
            (
                "!<tag:yaml.org,2002:int> abc",
                r#"could not read "abc" as tag:yaml.org,2002:int"#,
            ),
            (
                "- !<tag:yaml.org,2002:binary> aGVsbG8=",
                "could not determine a constructor for the tag 'tag:yaml.org,2002:binary' at line 1, column 3",
            ),
            (
                "- !<tag:yaml.org,2002:seq> {a: 1}",
                "could not determine a constructor for the tag 'tag:yaml.org,2002:seq' at line 1, column 3",
            ),
            (
                "- !<tag:yaml.org,2002:str> [1]",
                "could not determine a constructor for the tag 'tag:yaml.org,2002:str' at line 1, column 3",
            ),
        ] {
            assert_eq!(load_yaml_single(text).unwrap_err(), err, "{text}");
        }
    }

    #[test]
    fn merge_keys_merge_and_written_keys_win() {
        let d = tempfile::tempdir_in(crate::sources::TEST_TMP).unwrap();
        let it = parse_tasklog_file(&write(
            d.path(),
            "m.yaml",
            b"b: &b {state: done, title: merged}\nid: t\n<<: *b\ntitle: own\nresults: [ok]\n",
        ))
        .unwrap();
        assert_eq!(
            (it.tags.as_str(), it.title.as_str()),
            ("done, as_of:mtime", "own")
        );
        let y = |text: &str| format_section("H", Some(&load_yaml_single(text).unwrap()));
        // expected values: PyYAML 6 safe_load of the same text, printed with str()
        assert_eq!(
            y("- &a {p: 1, q: 1}\n- &b {q: 2, r: 2}\n- {<<: [*a, *b], r: 9}\n"),
            "H:\n- {'p': 1, 'q': 1}\n- {'q': 2, 'r': 2}\n- {'q': 1, 'r': 9, 'p': 1}",
            "an earlier mapping in the list wins; a written key wins over all"
        );
        assert_eq!(
            y("- &a {p: 1}\n- {k: 0, <<: *a, p: 3}\n- {<<: {z: 1, <<: *a}}\n"),
            "H:\n- p: 1\n- {'p': 3, 'k': 0}\n- {'p': 1, 'z': 1}",
            "a one-key mapping reads as its line"
        );
        assert_eq!(
            y("- {'<<': 1, x: <<}\n- [<<]\n"),
            "H:\n- {'<<': 1, 'x': '<<'}\n- ['<<']",
            "a quoted `<<` key and a `<<` value are text"
        );
        for (text, err) in [
            (
                "{<<: 5}",
                "expected a mapping or list of mappings for merging, but found a scalar",
            ),
            (
                "{<<: [{a: 1}, [b]]}",
                "expected a mapping or list of mappings for merging, but found a list",
            ),
            (
                "- &a {p: 1}\n- {<<: *a, <<: {q: 2}}\n",
                "a mapping holds more than one merge key `<<`; list the mappings in one: `<<: [*a, *b]`",
            ),
        ] {
            assert_eq!(load_yaml_single(text).unwrap_err(), err, "{text}");
        }
    }

    #[test]
    fn a_merge_counts_its_copy_like_an_alias() {
        // the anchored mapping costs 1 + 1000 * (key 5, its rehash 5, value 2) = 12,001; each
        // `{<<: *a}` copies it once as an alias and once more as a merge
        let anchor = format!(
            "- &a {{{}}}\n",
            (0..1000)
                .map(|i| format!("k{i:03}: 0"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let merged = |n: usize| format!("{anchor}{}", "- {<<: *a}\n".repeat(n));
        let YamlOwned::Sequence(xs) = load_yaml_single(&merged(20)).unwrap() else {
            panic!("a list");
        };
        assert!(
            xs.iter()
                .all(|x| matches!(x, YamlOwned::Mapping(m) if m.len() == 1000)),
            "20 merges cost 480,040"
        );
        assert_eq!(
            load_yaml_single(&merged(40)).unwrap_err(),
            "YAML document expands to too many nodes (its aliases copy more than 750000 nodes and \
             scalar bytes)",
            "40 merges cost 960,080, where the aliases alone cost 480,040"
        );
    }

    #[test]
    fn a_non_specific_tag_on_a_list_or_mapping_reads_its_contents() {
        // expected values: the 0.7.0 import (YAML 1.1 loader) of the same files
        let d = tempfile::tempdir_in(crate::sources::TEST_TMP).unwrap();
        let it = parse_tasklog_file(&write(
            d.path(),
            "a.yaml",
            b"a: &a {p: 1}\nid: t\ntitle: ! [x]\nresults:\n  - ! {x: 1, y: [1, 2]}\n  - ! [a, b]\n  \
              - ! {<<: *a, q: 2}\n  - ! {x: [! {y: 1}]}\ncommits: ! [abc, 08047812]\n",
        ))
        .unwrap();
        assert_eq!(it.title, "['x']");
        assert_eq!(
            it.body,
            "Results:\n- {'x': 1, 'y': [1, 2]}\n- ['a', 'b']\n- {'p': 1, 'q': 2}\n- {'x': [{'y': 1}]}",
            "a `<<` inside a `!` mapping merges"
        );
        assert_eq!(
            it.evidence, "abc, 08047812",
            "a `!` list of commits is iterated"
        );
        let it = parse_tasklog_file(&write(d.path(), "b.yaml", b"--- !\nid: t\nresults: [a]\n"))
            .unwrap();
        assert_eq!(
            (it.source.as_str(), it.body.as_str()),
            ("task:t", "Results:\n- a"),
            "a document tagged `!` is a mapping of task log fields"
        );
        assert_eq!(
            load_yaml_single("! [yes, 1.0e-7, 12, \"q\"]").unwrap(),
            load_yaml_single("[yes, 1.0e-7, 12, \"q\"]").unwrap(),
            "the scalars inside read as if the list had no tag"
        );
    }

    #[test]
    fn an_alias_of_a_merge_key_is_a_merge_key() {
        assert_eq!(
            load_yaml_single(
                "a: &a {p: 1}\nid: t\nresults:\n  - &k <<\n  - {<<: {q: 2}, *k : *a}\n"
            )
            .unwrap_err(),
            "a mapping holds more than one merge key `<<`; list the mappings in one: `<<: [*a, *b]`",
        );
        let y = |text: &str| format_section("H", Some(&load_yaml_single(text).unwrap()));
        assert_eq!(
            y("- &k <<\n- {*k : {q: 2}, z: 1}\n- &s '<<'\n- {<<: {q: 2}, *s : 1}\n"),
            "H:\n- <<\n- {'q': 2, 'z': 1}\n- <<\n- {'q': 2, '<<': 1}",
            "one merge key through an alias merges; an alias of a quoted `<<` is a plain key"
        );
        // as in a_merge_counts_its_copy_like_an_alias: the anchored mapping costs 12,001; each
        // `{*k : *a}` costs 3 for `*k`, 12,001 for `*a` and 12,001 more for the merge
        let anchor = format!(
            "- &k <<\n- &a {{{}}}\n",
            (0..1000)
                .map(|i| format!("k{i:03}: 0"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let merged = |n: usize| format!("{anchor}{}", "- {*k : *a}\n".repeat(n));
        assert!(
            load_yaml_single(&merged(20)).is_ok(),
            "20 merges cost 480,100"
        );
        assert_eq!(
            load_yaml_single(&merged(40)).unwrap_err(),
            "YAML document expands to too many nodes (its aliases copy more than 750000 nodes and \
             scalar bytes)",
            "40 merges cost 960,200, where the aliases alone cost 480,160"
        );
    }

    #[test]
    fn yaml12_yes_on_stay_strings() {
        let d = tempfile::tempdir_in(crate::sources::TEST_TMP).unwrap();
        let p = write(
            d.path(),
            "y.yaml",
            b"id: y\ntitle: on\nresults:\n  - yes\n  - on\n",
        );
        let it = parse_tasklog_file(&p).unwrap();
        assert_eq!(it.title, "on");
        assert_eq!(it.body, "Results:\n- yes\n- on");
    }
}
