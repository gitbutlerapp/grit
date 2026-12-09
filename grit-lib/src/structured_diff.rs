//! Structured line diffs for CLI and embedders (`grit diff`, `grit show`).
//!
//! Preserves line-ending details (CRLF vs LF, missing newline at EOF), mode-only
//! changes, hunk line counts, and optional UTF-8 lossy decoding markers — without
//! relying on unified patch text parsing.

use std::borrow::Cow;

use similar::{ChangeTag, TextDiff};

use crate::diff::options::DiffOptions;
use crate::objects::FileMode;

#[path = "diff/line_engine.rs"]
mod line_engine;

#[cfg(test)]
pub(crate) use line_engine::structured_hunk_for_id_from_unified_slice;
pub(crate) use line_engine::{
    hash_hunk_body_from_unified_slice, hunk_body_digest_from_unified_slice,
};

/// Bytes of one file side prepared for diffing.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SideBytes {
    /// Raw file contents.
    pub data: Vec<u8>,
    /// `true` when [`SideBytes::text`] used lossy UTF-8 decoding.
    pub encoding_lossy: bool,
    /// Byte length of this side; kept when [`Self::data`] is dropped for binary diffs.
    pub size: u64,
}

impl SideBytes {
    /// Decode as text for diffing (NUL in the first 8 KiB ⇒ treat as binary upstream).
    #[must_use]
    pub fn from_bytes(data: Vec<u8>) -> Self {
        let size = data.len() as u64;
        let encoding_lossy = !data.is_empty() && std::str::from_utf8(&data).is_err();
        Self {
            data,
            encoding_lossy,
            size,
        }
    }

    /// A side whose bytes were not read: an empty payload that keeps its known on-disk byte
    /// length (binary stats, skipped reads).
    #[must_use]
    pub fn unread(size: u64) -> Self {
        Self {
            data: Vec::new(),
            encoding_lossy: false,
            size,
        }
    }

    /// On-disk byte length of this side.
    #[must_use]
    pub fn byte_len(&self) -> u64 {
        self.size
    }

    /// Lossy UTF-8 view of [`Self::data`].
    #[must_use]
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.data).into_owned()
    }
}

/// One run of text within a line, with optional intra-line emphasis.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde-models", derive(serde::Serialize))]
#[non_exhaustive]
pub struct StructuredSegment {
    /// Visible characters for this run (may be a substring of the line).
    pub text: String,
    /// When `true`, render with intra-line emphasis (word-level diff).
    pub emphasis: bool,
}

/// Kind of line in a structured hunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde-models", derive(serde::Serialize))]
#[cfg_attr(feature = "serde-models", serde(rename_all = "snake_case"))]
pub enum StructuredLineKind {
    /// Unchanged context line present on both sides.
    Context,
    /// Line added on the new side.
    Add,
    /// Line removed from the old side.
    Del,
}

/// One rendered line in a structured hunk.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde-models", derive(serde::Serialize))]
#[non_exhaustive]
pub struct StructuredLine {
    /// Whether this line is context, an addition, or a deletion.
    pub kind: StructuredLineKind,
    /// 1-based line number on the old side, when applicable.
    pub old: Option<usize>,
    /// 1-based line number on the new side, when applicable.
    pub new: Option<usize>,
    /// Text runs that make up the rendered line.
    pub segments: Vec<StructuredSegment>,
    /// Git `\ No newline at end of file` on this side.
    pub no_newline_at_eof: bool,
}

/// A contiguous run of changes plus surrounding context.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde-models", derive(serde::Serialize))]
#[non_exhaustive]
pub struct StructuredHunk {
    /// 1-based starting line on the old side (unified hunk header).
    pub old_start: usize,
    /// 1-based starting line on the new side.
    pub new_start: usize,
    /// Number of old-side lines in this hunk (including context).
    pub old_lines: usize,
    /// Number of new-side lines in this hunk (including context).
    pub new_lines: usize,
    /// Optional `@@` function/context header copied from Git patch text.
    pub context: Option<String>,
    /// Rendered lines in hunk order.
    pub lines: Vec<StructuredLine>,
}

/// Line-level diff of two text sides (no file metadata).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct StructuredTextDiff {
    /// Line hunks between two text sides (no paths or modes).
    pub hunks: Vec<StructuredHunk>,
}

/// File metadata plus a structured line diff.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct StructuredFileDiff {
    /// Old git mode (octal string), when present.
    pub old_mode: Option<String>,
    /// New git mode (octal string), when present.
    pub new_mode: Option<String>,
    /// Old side required lossy UTF-8 decoding.
    pub old_encoding_lossy: bool,
    /// New side required lossy UTF-8 decoding.
    pub new_encoding_lossy: bool,
    /// Structured line hunks for this file pair.
    pub hunks: Vec<StructuredHunk>,
}

/// Pre-split line bodies for O(1) lookup while building hunks.
#[derive(Debug, Clone)]
struct TextLines<'a> {
    lines: Vec<&'a str>,
}

impl<'a> TextLines<'a> {
    fn from_text(text: &'a str) -> Self {
        let (parts, _) = lines_with_trailing_newline(text);
        Self {
            lines: parts.into_iter().map(strip_diff_newline_only).collect(),
        }
    }
}

/// `data` as text when Git treats it as UTF-8 (see [`crate::commit_encoding::is_strict_utf8`]).
fn strict_utf8_text(data: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(data).ok()?;
    crate::commit_encoding::first_noncharacter(text)
        .is_none()
        .then_some(text)
}

/// Decode both blob sides for line diffing, matching `write_patch_unified_body_from_bytes`.
///
/// Both sides borrow the blob bytes when each is strict UTF-8; when either is not, both
/// decode as Latin-1 so distinct bytes stay distinct lines. Line stats run this on every
/// changed file, so the common UTF-8 case must not copy.
#[must_use]
pub(crate) fn text_bytes_for_diff_paired<'o, 'n>(
    old: &'o [u8],
    new: &'n [u8],
) -> (Cow<'o, str>, Cow<'n, str>) {
    if let Some(old_text) = strict_utf8_text(old) {
        if let Some(new_text) = strict_utf8_text(new) {
            return (Cow::Borrowed(old_text), Cow::Borrowed(new_text));
        }
    }
    (
        Cow::Owned(crate::commit_encoding::decode_latin1(old)),
        Cow::Owned(crate::commit_encoding::decode_latin1(new)),
    )
}

/// Decode paired sides for structured diffs and line stats (see [`text_bytes_for_diff_paired`]).
#[must_use]
pub(crate) fn side_texts_for_diff<'o, 'n>(
    old: &'o SideBytes,
    new: &'n SideBytes,
) -> (Cow<'o, str>, Cow<'n, str>) {
    text_bytes_for_diff_paired(&old.data, &new.data)
}

/// Like [`structured_text_diff`] but accepts borrowed text when sides are valid UTF-8.
fn structured_text_diff_cow(
    old_text: Cow<'_, str>,
    new_text: Cow<'_, str>,
    options: DiffOptions,
) -> StructuredTextDiff {
    structured_text_diff(old_text.as_ref(), new_text.as_ref(), options)
}

/// Build a structured line diff from two decoded text sides.
#[must_use]
pub fn structured_text_diff(
    old_text: &str,
    new_text: &str,
    options: DiffOptions,
) -> StructuredTextDiff {
    let mut hunks =
        line_engine::line_hunks(old_text, new_text, &options, options.function_context, None);
    if options.word_level_inline {
        apply_word_level_inline(&mut hunks, old_text, new_text);
    }
    StructuredTextDiff { hunks }
}

fn apply_word_level_inline(hunks: &mut [StructuredHunk], old_text: &str, new_text: &str) {
    let old = TextLines::from_text(old_text);
    let new = TextLines::from_text(new_text);

    for hunk in &mut *hunks {
        let mut i = 0usize;
        while i < hunk.lines.len() {
            if hunk.lines[i].kind != StructuredLineKind::Del {
                i += 1;
                continue;
            }
            let del_start = i;
            while i < hunk.lines.len() && hunk.lines[i].kind == StructuredLineKind::Del {
                i += 1;
            }
            let add_start = i;
            while i < hunk.lines.len() && hunk.lines[i].kind == StructuredLineKind::Add {
                i += 1;
            }
            let del_end = i.min(add_start);
            let add_end = i;
            if del_end > del_start && add_end > add_start {
                let del_count = del_end - del_start;
                let add_count = add_end - add_start;
                let pairs = del_count.min(add_count);
                for p in 0..pairs {
                    let del_idx = del_start + p;
                    let add_idx = add_start + p;
                    let (left, right) = hunk.lines.split_at_mut(add_idx);
                    let del_line = &mut left[del_idx];
                    let add_line = &mut right[0];
                    emphasize_replace_line_pair(del_line, add_line);
                }
            }
        }
    }

    pin_canonical_line_text(hunks, &old.lines, &new.lines);
}

fn emphasize_replace_line_pair(del: &mut StructuredLine, add: &mut StructuredLine) {
    let old_line = del.segments[0].text.clone();
    let new_line = add.segments[0].text.clone();
    let diff = TextDiff::from_words(&old_line, &new_line);
    del.segments = word_segments_from_diff(&diff, &old_line, true);
    add.segments = word_segments_from_diff(&diff, &new_line, false);
}

fn word_segments_from_diff(
    diff: &TextDiff<'_, '_, str>,
    full_line: &str,
    old_side: bool,
) -> Vec<StructuredSegment> {
    let mut segments: Vec<StructuredSegment> = Vec::new();
    for change in diff.iter_all_changes() {
        let is_this_side = match change.tag() {
            ChangeTag::Delete => old_side,
            ChangeTag::Insert => !old_side,
            ChangeTag::Equal => true,
        };
        if !is_this_side {
            continue;
        }
        let emphasis = change.tag() != ChangeTag::Equal;
        let text = change.value().to_owned();
        if text.is_empty() {
            continue;
        }
        if let Some(last) = segments.last_mut() {
            if last.emphasis == emphasis {
                last.text.push_str(&text);
                continue;
            }
        }
        segments.push(StructuredSegment { text, emphasis });
    }
    if segments.is_empty() && !full_line.is_empty() {
        segments.push(StructuredSegment {
            text: full_line.to_owned(),
            emphasis: false,
        });
    }
    reconcile_segments_with_line(&mut segments, full_line);
    segments
}

/// One O(n) pass: `similar` may drop `\r` in inline segments; restore from precomputed lines.
fn pin_canonical_line_text(hunks: &mut [StructuredHunk], old_lines: &[&str], new_lines: &[&str]) {
    for hunk in hunks {
        for line in &mut hunk.lines {
            let canonical = match line.kind {
                StructuredLineKind::Del | StructuredLineKind::Context => line
                    .old
                    .and_then(|n| old_lines.get(n.saturating_sub(1)).copied()),
                StructuredLineKind::Add => line
                    .new
                    .and_then(|n| new_lines.get(n.saturating_sub(1)).copied()),
            };
            let Some(canonical) = canonical else {
                continue;
            };
            // Deleted lines always end up as exactly one segment.
            let collapse = line.kind == StructuredLineKind::Del && line.segments.len() != 1;
            if collapse || !segments_render_as(&line.segments, canonical) {
                let emphasis = line.segments.iter().any(|s| s.emphasis);
                line.segments = vec![StructuredSegment {
                    text: canonical.to_owned(),
                    emphasis,
                }];
            }
        }
    }
}

/// Whether the concatenated segment texts equal `text`, without allocating.
fn segments_render_as(segments: &[StructuredSegment], text: &str) -> bool {
    let mut rest = text;
    for segment in segments {
        match rest.strip_prefix(segment.text.as_str()) {
            Some(tail) => rest = tail,
            None => return false,
        }
    }
    rest.is_empty()
}

/// Line bodies for JSON/human display: UTF-8 lossy per line (preserves `\r` inside lines).
fn lossy_line_bodies_from_bytes(data: &[u8]) -> Vec<String> {
    if data.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut start = 0usize;
    for (i, &b) in data.iter().enumerate() {
        if b == b'\n' {
            lines.push(String::from_utf8_lossy(&data[start..i]).into_owned());
            start = i + 1;
        }
    }
    if start < data.len() {
        lines.push(String::from_utf8_lossy(&data[start..]).into_owned());
    }
    lines
}

/// After a Latin-1 line diff, replace hunk text with per-line lossy UTF-8 for display.
fn rewrite_hunk_lines_to_lossy(hunks: &mut [StructuredHunk], old: &[u8], new: &[u8]) {
    let old_lines = lossy_line_bodies_from_bytes(old);
    let new_lines = lossy_line_bodies_from_bytes(new);
    for hunk in hunks {
        for line in &mut hunk.lines {
            let display = match line.kind {
                StructuredLineKind::Del | StructuredLineKind::Context => {
                    line.old.and_then(|n| old_lines.get(n.saturating_sub(1)))
                }
                StructuredLineKind::Add => {
                    line.new.and_then(|n| new_lines.get(n.saturating_sub(1)))
                }
            };
            let Some(text) = display else {
                continue;
            };
            line.segments = vec![StructuredSegment {
                text: text.clone(),
                emphasis: false,
            }];
        }
    }
}

/// Build a structured file diff including mode metadata from a tree diff entry.
#[must_use]
pub fn structured_file_diff(
    old_mode: FileMode,
    new_mode: FileMode,
    old: &SideBytes,
    new: &SideBytes,
    options: DiffOptions,
) -> StructuredFileDiff {
    let old_mode = old_mode.octal_if_present();
    let new_mode = new_mode.octal_if_present();
    let (old_text, new_text) = side_texts_for_diff(old, new);
    let word_level = options.word_level_inline;
    let function_context = options.function_context;
    let mut hunks =
        structured_text_diff_cow(Cow::Borrowed(&old_text), Cow::Borrowed(&new_text), options).hunks;
    let lossy_sides = old.encoding_lossy || new.encoding_lossy;
    if lossy_sides {
        rewrite_hunk_lines_to_lossy(&mut hunks, &old.data, &new.data);
        if word_level {
            let old_lossy = String::from_utf8_lossy(&old.data);
            let new_lossy = String::from_utf8_lossy(&new.data);
            apply_word_level_inline(&mut hunks, &old_lossy, &new_lossy);
        }
        if function_context {
            let old_lossy = String::from_utf8_lossy(&old.data);
            let old_bodies = old_line_bodies_for_context(&old_lossy);
            for hunk in &mut hunks {
                hunk.context = enclosing_function_context(&old_bodies, hunk.old_start, None);
            }
        }
    }
    StructuredFileDiff {
        old_mode,
        new_mode,
        old_encoding_lossy: old.encoding_lossy,
        new_encoding_lossy: new.encoding_lossy,
        hunks,
    }
}

/// Split on `\n` only so `\r` stays inside line bodies (Git CRLF parity).
fn lines_with_trailing_newline(text: &str) -> (Vec<&str>, bool) {
    if text.is_empty() {
        return (Vec::new(), false);
    }
    let ends_nl = text.ends_with('\n');
    let mut parts: Vec<&str> = text.split('\n').collect();
    if ends_nl && parts.last() == Some(&"") {
        parts.pop();
    }
    (parts, ends_nl)
}

fn strip_diff_newline_only(s: &str) -> &str {
    s.strip_suffix('\n').unwrap_or(s)
}

/// Old-side line bodies for structured hunk metadata (CRLF-safe split).
pub(crate) fn old_line_bodies_for_context(text: &str) -> Vec<&str> {
    TextLines::from_text(text).lines
}

/// Nearest enclosing definition line above a 1-based old hunk start (Git `-W` style).
pub(crate) fn enclosing_function_context(
    lines: &[&str],
    old_start_1based: usize,
    funcname_matcher: Option<&crate::userdiff::FuncnameMatcher>,
) -> Option<String> {
    if old_start_1based == 0 {
        return None;
    }
    function_context(lines, old_start_1based.saturating_sub(1), funcname_matcher)
}

fn function_context(
    lines: &[&str],
    start_0based: usize,
    funcname_matcher: Option<&crate::userdiff::FuncnameMatcher>,
) -> Option<String> {
    if let Some(matcher) = funcname_matcher {
        let header = format!("@@ -{},1 +0,0 @@", start_0based.saturating_add(1));
        return crate::diff::core::extract_function_context(&header, lines, Some(matcher), None);
    }
    lines[..start_0based.min(lines.len())]
        .iter()
        .rev()
        .find_map(|line| {
            let first = line.chars().next()?;
            (first.is_alphabetic() || first == '_').then(|| line.trim_end().to_owned())
        })
}

/// Fill [`StructuredHunk::context`] from a path's diff driver when not already set (`-W`).
pub(crate) fn apply_patch_funcname_to_hunks(
    hunks: &mut [StructuredHunk],
    old_text: &str,
    funcname_matcher: Option<&crate::userdiff::FuncnameMatcher>,
) {
    let Some(matcher) = funcname_matcher else {
        return;
    };
    let old_lines = old_line_bodies_for_context(old_text);
    for hunk in hunks.iter_mut() {
        if hunk.context.is_some() {
            continue;
        }
        let header = format!(
            "@@ -{},{} +{},{} @@",
            hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines
        );
        hunk.context =
            crate::diff::core::extract_function_context(&header, &old_lines, Some(matcher), None);
    }
}

fn reconcile_segments_with_line(segments: &mut Vec<StructuredSegment>, full_line: &str) {
    if full_line.is_empty() {
        return;
    }
    let rendered: String = segments.iter().map(|s| s.text.as_str()).collect();
    if rendered != full_line {
        let emphasis = segments.iter().any(|s| s.emphasis);
        segments.clear();
        segments.push(StructuredSegment {
            text: full_line.to_owned(),
            emphasis,
        });
    }
}

/// Format one unified hunk range side (`1`, `1,2`, or `0,0`).
#[must_use]
pub fn format_hunk_range(start: usize, count: usize) -> String {
    if count == 0 {
        "0,0".to_owned()
    } else if count == 1 {
        start.to_string()
    } else {
        format!("{start},{count}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git_diff(old: &str, new: &str) -> String {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("f.txt");
        std::fs::write(&path, old).expect("write old");
        Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .current_dir(tmp.path())
            .status()
            .expect("git init");
        Command::new("git")
            .args(["config", "user.email", "t@e.com"])
            .current_dir(tmp.path())
            .status()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "T"])
            .current_dir(tmp.path())
            .status()
            .unwrap();
        Command::new("git")
            .args(["add", "f.txt"])
            .current_dir(tmp.path())
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-qm", "init"])
            .current_dir(tmp.path())
            .status()
            .unwrap();
        std::fs::write(&path, new).expect("write new");
        let out = Command::new("git")
            .args(["diff", "f.txt"])
            .current_dir(tmp.path())
            .output()
            .expect("git diff");
        String::from_utf8(out.stdout).expect("utf8")
    }

    fn parse_hunk_header(patch: &str) -> (usize, usize, usize, usize) {
        let line = patch.lines().find(|l| l.starts_with("@@")).expect("hunk");
        let rest = line.strip_prefix("@@ ").expect("prefix");
        let (old_part, new_part) = rest.split_once(" +").expect("plus");
        let old_part = old_part.strip_prefix('-').expect("minus");
        let (os, ol) = parse_range(old_part.split(' ').next().expect("old"));
        let new_part = new_part.split(" @@").next().expect("close");
        let (ns, nl) = parse_range(new_part);
        (os, ol, ns, nl)
    }

    fn parse_range(s: &str) -> (usize, usize) {
        if let Some((a, b)) = s.split_once(',') {
            (a.parse().expect("start"), b.parse().expect("count"))
        } else {
            (s.parse().expect("start"), 1)
        }
    }

    #[test]
    fn lines_with_trailing_newline_splits_crlf() {
        let (parts, ends) = lines_with_trailing_newline("a\r\nb\r\n");
        assert!(ends);
        assert_eq!(parts, ["a\r", "b\r"]);
    }

    #[test]
    fn text_lines_from_text_preserves_cr() {
        let t = TextLines::from_text("a\r\nb\r\n");
        assert_eq!(t.lines[0], "a\r");
    }

    #[test]
    fn crlf_to_lf_shows_carriage_return_on_removed_lines() {
        let old = "a\r\nb\r\n";
        let new = "a\nb\n";
        let d = structured_text_diff(old, new, DiffOptions::default());
        let del: Vec<_> = d.hunks[0]
            .lines
            .iter()
            .filter(|l| l.kind == StructuredLineKind::Del)
            .collect();
        assert_eq!(del[0].segments[0].text, "a\r");
    }

    #[test]
    fn trailing_newline_only_change_sets_no_newline_flag() {
        let old = "line1\nline2";
        let new = "line1\nline2\n";
        let d = structured_text_diff(old, new, DiffOptions::default());
        let del = d.hunks[0]
            .lines
            .iter()
            .find(|l| l.kind == StructuredLineKind::Del)
            .expect("deleted line2");
        assert!(del.no_newline_at_eof);
    }

    #[test]
    fn context_last_line_without_eof_newline_is_marked() {
        let old = "old\nlast";
        let new = "new\nlast";
        let d = structured_text_diff(old, new, DiffOptions::default());
        let ctx = d.hunks[0]
            .lines
            .iter()
            .find(|l| l.kind == StructuredLineKind::Context && l.segments[0].text == "last")
            .expect("context last");
        assert!(ctx.no_newline_at_eof);
    }

    #[test]
    fn segments_render_as_compares_concatenation() {
        let seg = |text: &str| StructuredSegment {
            text: text.into(),
            emphasis: false,
        };
        assert!(segments_render_as(&[], ""));
        assert!(!segments_render_as(&[], "a"));
        assert!(segments_render_as(&[seg("ab"), seg("c")], "abc"));
        assert!(!segments_render_as(&[seg("ab"), seg("c")], "abcd"));
        assert!(!segments_render_as(&[seg("ab"), seg("x")], "abc"));
        assert!(!segments_render_as(&[seg("abcd")], "abc"));
    }

    fn line_text(line: &StructuredLine) -> String {
        line.segments.iter().map(|s| s.text.as_str()).collect()
    }

    #[test]
    fn word_level_inline_keeps_canonical_line_text() {
        let old = "keep\nfoo bar baz\n\nend\n";
        let new = "keep\nfoo qux baz\nfilled\nend\n";
        let plain = structured_text_diff(
            old,
            new,
            DiffOptions::default().with_word_level_inline(false),
        );
        let inline = structured_text_diff(
            old,
            new,
            DiffOptions::default().with_word_level_inline(true),
        );
        assert_eq!(plain.hunks.len(), inline.hunks.len());
        for (p, i) in plain.hunks.iter().zip(&inline.hunks) {
            assert_eq!(p.lines.len(), i.lines.len());
            for (pl, il) in p.lines.iter().zip(&i.lines) {
                assert_eq!((pl.kind, pl.old, pl.new), (il.kind, il.old, il.new));
                assert_eq!(line_text(pl), line_text(il));
                if il.kind == StructuredLineKind::Del {
                    assert_eq!(
                        il.segments.len(),
                        1,
                        "deleted lines collapse to one segment"
                    );
                }
            }
        }
        let dels: Vec<_> = inline.hunks[0]
            .lines
            .iter()
            .filter(|l| l.kind == StructuredLineKind::Del)
            .collect();
        assert_eq!(line_text(dels[0]), "foo bar baz");
        assert!(dels[0].segments[0].emphasis);
        assert_eq!(line_text(dels[1]), "");
        let add = inline.hunks[0]
            .lines
            .iter()
            .find(|l| l.kind == StructuredLineKind::Add)
            .expect("added line");
        assert_eq!(line_text(add), "foo qux baz");
        assert!(add.segments.len() > 1, "added line keeps word segments");
    }

    fn git_diff_u0(old: &str, new: &str) -> String {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("f.txt");
        std::fs::write(&path, old).expect("write old");
        Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .current_dir(tmp.path())
            .status()
            .expect("git init");
        for (k, v) in [("user.email", "t@e.com"), ("user.name", "T")] {
            Command::new("git")
                .args(["config", k, v])
                .current_dir(tmp.path())
                .status()
                .unwrap();
        }
        Command::new("git")
            .args(["add", "f.txt"])
            .current_dir(tmp.path())
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-qm", "init"])
            .current_dir(tmp.path())
            .status()
            .unwrap();
        std::fs::write(&path, new).expect("write new");
        let out = Command::new("git")
            .args(["diff", "-U0", "f.txt"])
            .current_dir(tmp.path())
            .output()
            .expect("git diff");
        String::from_utf8(out.stdout).expect("utf8")
    }

    #[cfg_attr(
        not(feature = "full-tests"),
        ignore = "starts system git or is heavy; run with --features full-tests"
    )]
    #[test]
    fn zero_context_insertion_anchor_matches_git() {
        let old = "a\nb\nc\n";
        let new = "a\nb\nX\nc\n";
        let patch = git_diff_u0(old, new);
        let (g_os, g_ol, g_ns, g_nl) = parse_hunk_header(&patch);
        let d = structured_text_diff(
            old,
            new,
            DiffOptions {
                context_lines: 0,
                ..DiffOptions::default()
            },
        );
        let h = &d.hunks[0];
        assert_eq!(
            (h.old_start, h.old_lines, h.new_start, h.new_lines),
            (g_os, g_ol, g_ns, g_nl)
        );
        assert_eq!((h.old_start, h.old_lines), (2, 0));
    }

    #[cfg_attr(
        not(feature = "full-tests"),
        ignore = "starts system git or is heavy; run with --features full-tests"
    )]
    #[test]
    fn zero_context_deletion_anchor_matches_git() {
        let old = "a\nb\nc\n";
        let new = "a\nc\n";
        let patch = git_diff_u0(old, new);
        let (g_os, g_ol, g_ns, g_nl) = parse_hunk_header(&patch);
        let d = structured_text_diff(
            old,
            new,
            DiffOptions {
                context_lines: 0,
                ..DiffOptions::default()
            },
        );
        let h = &d.hunks[0];
        assert_eq!(
            (h.old_start, h.old_lines, h.new_start, h.new_lines),
            (g_os, g_ol, g_ns, g_nl)
        );
        assert_eq!((h.new_start, h.new_lines), (1, 0));
    }

    #[cfg_attr(
        not(feature = "full-tests"),
        ignore = "starts system git or is heavy; run with --features full-tests"
    )]
    #[test]
    fn structured_hunk_retains_enclosing_function_context() {
        let old = "fn foo() {\n  let x = 1;\n}\n";
        let new = "fn foo() {\n  let x = 2;\n}\n";
        let mut opts = DiffOptions::default();
        opts.function_context = true;
        let d = structured_text_diff(old, new, opts);
        let h = &d.hunks[0];
        assert_eq!(h.context.as_deref(), Some("fn foo() {"));
    }

    #[cfg_attr(
        not(feature = "full-tests"),
        ignore = "starts system git or is heavy; run with --features full-tests"
    )]
    #[test]
    fn insert_into_empty_file_matches_git_hunk_header() {
        let patch = git_diff("", "x\n");
        let (g_os, g_ol, g_ns, g_nl) = parse_hunk_header(&patch);
        let d = structured_text_diff("", "x\n", DiffOptions::default());
        let h = &d.hunks[0];
        assert_eq!(
            (h.old_start, h.old_lines, h.new_start, h.new_lines),
            (g_os, g_ol, g_ns, g_nl)
        );
        assert_eq!((h.old_start, h.old_lines), (0, 0));
    }

    #[cfg_attr(
        not(feature = "full-tests"),
        ignore = "starts system git or is heavy; run with --features full-tests"
    )]
    #[test]
    fn delete_to_empty_matches_git_hunk_header() {
        let patch = git_diff("x\n", "");
        let (g_os, g_ol, g_ns, g_nl) = parse_hunk_header(&patch);
        let d = structured_text_diff("x\n", "", DiffOptions::default());
        let h = &d.hunks[0];
        assert_eq!(
            (h.old_start, h.old_lines, h.new_start, h.new_lines),
            (g_os, g_ol, g_ns, g_nl)
        );
        assert_eq!((h.new_start, h.new_lines), (0, 0));
    }

    #[cfg_attr(
        not(feature = "full-tests"),
        ignore = "starts system git or is heavy; run with --features full-tests"
    )]
    #[test]
    fn line_level_multiple_hunks_match_git() {
        let old = "keep\nchange-a\nmid\nchange-b\nend\n";
        let new = "keep\nCHANGE-A\nmid\nCHANGE-B\nend\n";
        let patch = git_diff_u0(old, new);
        let git_hunks: Vec<_> = patch.lines().filter(|l| l.starts_with("@@")).collect();
        assert_eq!(git_hunks.len(), 2);
        let d = structured_text_diff(
            old,
            new,
            DiffOptions {
                context_lines: 0,
                word_level_inline: false,
                ..DiffOptions::default()
            },
        );
        assert_eq!(d.hunks.len(), 2);
        for (h, header) in d.hunks.iter().zip(git_hunks) {
            let (g_os, g_ol, g_ns, g_nl) = parse_hunk_header(&format!("{header}\n"));
            assert_eq!(
                (h.old_start, h.old_lines, h.new_start, h.new_lines),
                (g_os, g_ol, g_ns, g_nl)
            );
        }
    }

    #[test]
    fn line_level_blank_line_in_hunk() {
        let old = "a\n\nb\n";
        let new = "a\nX\n\nb\n";
        let d = structured_text_diff(
            old,
            new,
            DiffOptions {
                context_lines: 1,
                word_level_inline: false,
                ..DiffOptions::default()
            },
        );
        assert!(!d.hunks.is_empty());
        assert!(
            d.hunks[0]
                .lines
                .iter()
                .any(|l| l.segments[0].text.is_empty() && l.kind == StructuredLineKind::Context)
                || d.hunks[0]
                    .lines
                    .iter()
                    .any(|l| l.segments[0].text.is_empty())
        );
    }

    #[test]
    fn line_level_missing_eof_newline_flag() {
        let old = "only";
        let new = "only\n";
        let d = structured_text_diff(
            old,
            new,
            DiffOptions {
                context_lines: 0,
                word_level_inline: false,
                ..DiffOptions::default()
            },
        );
        let h = &d.hunks[0];
        let add = h
            .lines
            .iter()
            .find(|l| l.kind == StructuredLineKind::Add)
            .expect("add line");
        assert!(add.no_newline_at_eof || h.lines.iter().any(|l| l.no_newline_at_eof));
    }

    #[test]
    fn hunk_header_counts_match_line_totals() {
        let old = "x\n";
        let new = "x\nmore\n";
        let d = structured_text_diff(
            old,
            new,
            DiffOptions {
                context_lines: 3,
                ..DiffOptions::default()
            },
        );
        let h = &d.hunks[0];
        assert_eq!(h.old_lines, 1);
        assert_eq!(h.new_lines, 2);
    }

    #[test]
    fn mode_only_change_has_empty_hunks() {
        let old = SideBytes::from_bytes(b"x\n".to_vec());
        let new = SideBytes::from_bytes(b"x\n".to_vec());
        let f = structured_file_diff(
            FileMode::REGULAR,
            FileMode::EXECUTABLE,
            &old,
            &new,
            DiffOptions::default(),
        );
        assert!(f.hunks.is_empty());
    }

    #[test]
    fn invalid_utf8_byte_edit_yields_one_hunk_with_lossy_segments() {
        let replacement = "\u{FFFD}";
        let old = SideBytes::from_bytes(vec![0xfe, b'\n']);
        let new = SideBytes::from_bytes(vec![0xff, b'\n']);
        let f = structured_file_diff(
            FileMode::REGULAR,
            FileMode::REGULAR,
            &old,
            &new,
            DiffOptions::default(),
        );
        assert!(f.old_encoding_lossy);
        assert!(f.new_encoding_lossy);
        assert_eq!(f.hunks.len(), 1);
        let del = f.hunks[0]
            .lines
            .iter()
            .find(|l| l.kind == StructuredLineKind::Del)
            .expect("deleted line");
        let add = f.hunks[0]
            .lines
            .iter()
            .find(|l| l.kind == StructuredLineKind::Add)
            .expect("added line");
        assert_eq!(del.segments[0].text, replacement);
        assert_eq!(add.segments[0].text, replacement);
    }

    #[test]
    fn paired_text_borrows_both_sides_when_both_are_strict_utf8() {
        let old = "caf\u{e9}\nline\n".as_bytes();
        let new = "caf\u{e9}\nline two\n".as_bytes();
        let (old_text, new_text) = text_bytes_for_diff_paired(old, new);
        assert!(matches!(old_text, Cow::Borrowed(_)), "old side was copied");
        assert!(matches!(new_text, Cow::Borrowed(_)), "new side was copied");
        assert_eq!(old_text, "caf\u{e9}\nline\n");
        assert_eq!(new_text, "caf\u{e9}\nline two\n");

        let (empty_old, empty_new) = text_bytes_for_diff_paired(b"", b"");
        assert!(matches!(empty_old, Cow::Borrowed("")));
        assert!(matches!(empty_new, Cow::Borrowed("")));
    }

    #[test]
    fn paired_text_decodes_both_sides_as_latin1_when_either_is_not_strict_utf8() {
        // Invalid UTF-8 on the new side only.
        let (old_text, new_text) = text_bytes_for_diff_paired(b"\xc3\xa9\n", b"\xff\n");
        assert_eq!(old_text, "\u{c3}\u{a9}\n");
        assert_eq!(new_text, "\u{ff}\n");
        // A non-character is valid for Rust but not for Git: still byte-oriented.
        let (old_text, new_text) = text_bytes_for_diff_paired(b"\xef\xbf\xbe\n", b"x\n");
        assert_eq!(old_text, "\u{ef}\u{bf}\u{be}\n");
        assert_eq!(new_text, "x\n");
    }

    #[test]
    fn byte_oriented_diff_decodes_utf8_context_as_latin1_on_both_sides() {
        let old = SideBytes::from_bytes(b"\xc3\xa9\nold\n".to_vec());
        let new = SideBytes::from_bytes(b"\xc3\xa9\n\xff\n".to_vec());
        assert!(!old.encoding_lossy);
        assert!(new.encoding_lossy);
        let f = structured_file_diff(
            FileMode::REGULAR,
            FileMode::REGULAR,
            &old,
            &new,
            DiffOptions::default(),
        );
        let stats = crate::diff::LineStat::from_hunks(&f.hunks);
        assert_eq!(
            stats,
            crate::diff::LineStat {
                insertions: 1,
                deletions: 1,
            }
        );
        assert_eq!(f.hunks.len(), 1);
    }

    #[test]
    fn invalid_utf8_within_line_yields_hunk_and_line_stat() {
        let replacement = "\u{FFFD}";
        let old = SideBytes::from_bytes(b"old \xff\n".to_vec());
        let new = SideBytes::from_bytes(b"old \xfe\n".to_vec());
        let options = DiffOptions::default();
        let f = structured_file_diff(FileMode::REGULAR, FileMode::REGULAR, &old, &new, options);
        assert_eq!(f.hunks.len(), 1);
        let del = f.hunks[0]
            .lines
            .iter()
            .find(|l| l.kind == StructuredLineKind::Del)
            .expect("del");
        let add = f.hunks[0]
            .lines
            .iter()
            .find(|l| l.kind == StructuredLineKind::Add)
            .expect("add");
        assert_eq!(del.segments[0].text, format!("old {replacement}"));
        assert_eq!(add.segments[0].text, format!("old {replacement}"));
        let stats = crate::diff::LineStat::from_hunks(&f.hunks);
        assert_eq!(stats.deletions, 1);
        assert_eq!(stats.insertions, 1);
    }
}
