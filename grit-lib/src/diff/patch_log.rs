//! Git-compatible `log -p` / `show` patch output streamed to a [`Write`](std::io::Write).

use crate::error::ObjectError;
use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;

use super::funcname_attrs::PatchFuncnameAttrs;
use super::path_attrs::DiffPathAttrs;
use super::structured::{StructuredFileDiff, StructuredLine, StructuredLineKind};
use crate::commit_pretty::{abbrev_hex, resolve_core_abbrev_len};
use crate::config::ConfigSet;
use crate::diff::core::extract_function_context;
use crate::diff::options::DiffOptions;
use crate::error::Result;
use crate::index::Index;
use crate::merge_file;
use crate::objects::CommitData;
use crate::objects::FileMode;
use crate::objects::{parse_commit, ObjectId, ObjectKind};
use crate::odb::Odb;
use crate::oid_abbrev_cache::OidAbbrevCache;
use crate::pack_store::PackReadContextGuard;
use crate::parallel::{run_ordered_batches, ParallelOp};
use crate::quote_path::format_diff_path_with_prefix;
use crate::repo::Repository;
use crate::repo::RepositoryError;
use crate::userdiff::FuncnameMatcher;
use crate::worktree_rules::WorktreeRules;

use super::merge_commit::commit_first_parent_diff_entries;
use super::merge_commit::DiffMerges;
use super::tree_content::load_odb_blob_side_for_diff;
use super::{empty_blob_oid, load_worktree_side_for_diff, zero_oid, DiffEntry, DiffStatus};

/// How much commit metadata precedes each patch in [`write_commit_log_patch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum LogPatchCommitHeader {
    /// `git log -p` default (commit line, author, date, indented message, then patch).
    #[default]
    Full,
    /// `git log -p --format=%H` (full oid line only, then patch).
    FormatPercentH,
}

/// Binary file encoding inside a log/show patch (`git log -p` vs `git diff --binary`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum LogPatchBinaryFormat {
    /// `Binary files a/... and b/... differ` (default for `git log -p`).
    #[default]
    LogShortMessage,
    /// `GIT binary patch` sections (`git diff --binary`, accepted by `git apply`).
    GitApplyBinaryPatch,
}

/// Options for [`write_commit_log_patch`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct LogPatchOptions {
    /// Unified diff hunk settings.
    pub diff: DiffOptions,
    /// Minimum abbreviated oid length (`core.abbrev`, default 7).
    pub abbrev_len: usize,
    /// Commit header shape before patches.
    pub commit_header: LogPatchCommitHeader,
    /// How to encode binary file changes in the patch body.
    pub binary_format: LogPatchBinaryFormat,
    /// Limit patches to these paths (entire tree when unscoped).
    pub pathspec: crate::pathspec::Pathspec,
    /// How to diff merge commits (`combined` omits apply-ready patch bodies).
    pub diff_merges: DiffMerges,
}

impl LogPatchOptions {
    /// Creates options that render patches with `diff`, using `git log -p` defaults for the
    /// rest: 7-hex-digit abbreviations, a full commit header, the default binary format, the
    /// whole tree, and combined diffs for merges.
    ///
    /// # Parameters
    ///
    /// - `diff`: unified diff hunk settings (algorithm, context, whitespace, renames).
    #[must_use]
    pub fn new(diff: DiffOptions) -> Self {
        Self {
            diff,
            abbrev_len: 7,
            commit_header: LogPatchCommitHeader::Full,
            binary_format: LogPatchBinaryFormat::default(),
            pathspec: crate::pathspec::Pathspec::entire_tree(
                crate::pathspec::PathspecGlobalFlags::default(),
            ),
            diff_merges: DiffMerges::Combined,
        }
    }

    /// Defaults matching `git log -p` on a typical repository: [`LogPatchOptions::new`]
    /// with diff settings read from `config`.
    #[must_use]
    pub fn git_default(config: &ConfigSet) -> Self {
        Self::new(DiffOptions::from_config(config))
    }

    /// Sets [`diff`](Self::diff).
    #[must_use]
    pub fn with_diff(mut self, diff: DiffOptions) -> Self {
        self.diff = diff;
        self
    }

    /// Sets [`abbrev_len`](Self::abbrev_len).
    #[must_use]
    pub const fn with_abbrev_len(mut self, abbrev_len: usize) -> Self {
        self.abbrev_len = abbrev_len;
        self
    }

    /// Sets [`commit_header`](Self::commit_header).
    #[must_use]
    pub fn with_commit_header(mut self, commit_header: LogPatchCommitHeader) -> Self {
        self.commit_header = commit_header;
        self
    }

    /// Sets [`binary_format`](Self::binary_format).
    #[must_use]
    pub fn with_binary_format(mut self, binary_format: LogPatchBinaryFormat) -> Self {
        self.binary_format = binary_format;
        self
    }

    /// Sets [`pathspec`](Self::pathspec).
    #[must_use]
    pub fn with_pathspec(mut self, pathspec: crate::pathspec::Pathspec) -> Self {
        self.pathspec = pathspec;
        self
    }

    /// Sets [`diff_merges`](Self::diff_merges).
    #[must_use]
    pub fn with_diff_merges(mut self, diff_merges: DiffMerges) -> Self {
        self.diff_merges = diff_merges;
        self
    }
}

/// Options for [`write_patch`] (`git diff --binary`-compatible output for `git apply`).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PatchTextOptions {
    /// Unified diff hunk settings (algorithm, context, whitespace, renames).
    pub diff: DiffOptions,
    /// Minimum abbreviated oid length on `index` lines for text files (`core.abbrev`).
    pub abbrev_len: usize,
}

impl PatchTextOptions {
    /// Resolve `core.abbrev` and attach line-diff options.
    ///
    /// # Errors
    ///
    /// Propagates config and ODB errors from abbrev resolution.
    pub fn from_repo(repo: &Repository, diff: DiffOptions) -> Result<Self> {
        let config = repo.config().snapshot()?.clone();
        Ok(Self {
            diff,
            abbrev_len: resolve_core_abbrev_len(&config, repo.odb())?,
        })
    }

    /// Creates a [`PatchTextOptions`] from its required fields.
    ///
    /// # Parameters
    ///
    /// - `diff`: unified diff hunk settings (algorithm, context, whitespace, renames).
    /// - `abbrev_len`: minimum abbreviated oid length on `index` lines for text files (`core.abbrev`).
    #[must_use]
    pub fn new(diff: DiffOptions, abbrev_len: usize) -> Self {
        Self { diff, abbrev_len }
    }

    /// Sets [`diff`](Self::diff).
    #[must_use]
    pub fn with_diff(mut self, diff: DiffOptions) -> Self {
        self.diff = diff;
        self
    }

    /// Sets [`abbrev_len`](Self::abbrev_len).
    #[must_use]
    pub const fn with_abbrev_len(mut self, abbrev_len: usize) -> Self {
        self.abbrev_len = abbrev_len;
        self
    }
}

/// Write `git diff --binary`-style patches for tree diff entries (for `git apply`).
///
/// Emits `diff --git` headers, `index` lines, unified hunks or `GIT binary patch` bodies.
///
/// # Errors
///
/// Propagates ODB reads, diff generation, and I/O errors.
pub fn write_patch<W: Write>(
    repo: &Repository,
    entries: &[DiffEntry],
    opts: &PatchTextOptions,
    out: &mut W,
) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let odb = repo.odb();
    super::tree_content::prefetch_tree_diff_blobs(odb, entries)?;
    let config = repo.config().snapshot()?.clone();
    let thread_policy = repo.thread_policy();
    let funcname_attrs = PatchFuncnameAttrs::load_for_diff(repo)?;
    let log_opts = LogPatchOptions {
        diff: opts.diff.clone(),
        abbrev_len: opts.abbrev_len,
        commit_header: LogPatchCommitHeader::FormatPercentH,
        binary_format: LogPatchBinaryFormat::GitApplyBinaryPatch,
        pathspec: crate::pathspec::Pathspec::entire_tree(
            crate::pathspec::PathspecGlobalFlags::default(),
        ),
        diff_merges: DiffMerges::FirstParent,
    };
    let abbrev_len = opts.abbrev_len;
    let mut abbrev_cache = OidAbbrevCache::new(abbrev_len);
    let oids = entries.iter().flat_map(|e| [e.old_oid, e.new_oid]);
    abbrev_cache.warm_for_patch_batch(repo, oids, &thread_policy, &config)?;
    let mut par_opts = thread_policy.resolve(ParallelOp::DiffContent, &config);
    par_opts.min_items = 0;
    par_opts.min_total_bytes = None;
    let n_workers = par_opts.threads.get();
    if n_workers <= 1 || entries.len() < 2 {
        for entry in entries {
            write_diff_entry_patch(
                out,
                repo,
                odb,
                entry,
                &log_opts,
                &mut abbrev_cache,
                &funcname_attrs,
                LogPatchBinaryFormat::GitApplyBinaryPatch,
                &config,
            )?;
        }
        return Ok(());
    }
    let store = odb.pack_store_for(odb.objects_dir());
    let warmed_cache = abbrev_cache;
    struct PatchWriteWorker {
        _read: PackReadContextGuard,
        abbrev: OidAbbrevCache,
    }
    let shared_attrs = funcname_attrs;
    run_ordered_batches(
        entries,
        1,
        n_workers,
        || PatchWriteWorker {
            _read: PackReadContextGuard::install(Arc::clone(&store)),
            abbrev: warmed_cache.clone(),
        },
        move |worker, entry| {
            let mut buf = Vec::new();
            write_diff_entry_patch(
                &mut buf,
                repo,
                odb,
                entry,
                &log_opts,
                &mut worker.abbrev,
                &shared_attrs,
                LogPatchBinaryFormat::GitApplyBinaryPatch,
                &config,
            )?;
            Ok(buf)
        },
        |_batch, chunks: Vec<Vec<u8>>| {
            for chunk in chunks {
                out.write_all(&chunk)?;
            }
            Ok(())
        },
    )
}

/// Write patch text from precomputed [`TreeDiffStructured`](super::tree_content::TreeDiffStructured) rows.
///
/// Use after [`Diff::structured`](super::Diff::structured) (or `grit diff`'s commit-range path) to avoid
/// recomputing line diffs.
///
/// # Errors
///
/// Propagates ODB reads and I/O errors.
pub fn write_patch_structured<W: Write>(
    repo: &Repository,
    items: &[super::tree_content::TreeDiffStructured],
    opts: &PatchTextOptions,
    out: &mut W,
) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let odb = repo.odb();
    let config = repo.config().snapshot()?.clone();
    let thread_policy = repo.thread_policy();
    let funcname_attrs = PatchFuncnameAttrs::load_for_diff(repo)?;
    let log_opts = LogPatchOptions {
        diff: opts.diff.clone(),
        abbrev_len: opts.abbrev_len,
        commit_header: LogPatchCommitHeader::FormatPercentH,
        binary_format: LogPatchBinaryFormat::GitApplyBinaryPatch,
        pathspec: crate::pathspec::Pathspec::entire_tree(
            crate::pathspec::PathspecGlobalFlags::default(),
        ),
        diff_merges: DiffMerges::FirstParent,
    };
    let mut abbrev_cache = OidAbbrevCache::new(opts.abbrev_len);
    let oids = items
        .iter()
        .flat_map(|item| [item.entry.old_oid, item.entry.new_oid]);
    abbrev_cache.warm_for_patch_batch(repo, oids, &thread_policy, &config)?;
    for item in items {
        write_diff_entry_patch_from_structured(
            out,
            repo,
            odb,
            &item.entry,
            &log_opts,
            &mut abbrev_cache,
            item.binary,
            &item.structured,
            &funcname_attrs,
            &config,
        )?;
    }
    Ok(())
}

fn write_structured_line<W: Write>(out: &mut W, prefix: char, line: &StructuredLine) -> Result<()> {
    write!(out, "{prefix}")?;
    for segment in &line.segments {
        write!(out, "{}", segment.text)?;
    }
    Ok(())
}

fn format_git_diff_hunk_side(start_1based: usize, line_count: usize) -> String {
    if line_count == 1 {
        format!("{start_1based}")
    } else {
        format!("{start_1based},{line_count}")
    }
}

#[allow(clippy::too_many_arguments)]
fn write_structured_unified_body<W: Write>(
    out: &mut W,
    git_old: &str,
    git_new: &str,
    old_mode: FileMode,
    new_mode: FileMode,
    structured: &StructuredFileDiff,
    old_content: &str,
    funcname_matcher: Option<&FuncnameMatcher>,
) -> Result<()> {
    const QUOTE_FULLY: bool = true;
    let old_path = if old_mode == FileMode::ABSENT {
        "/dev/null".to_owned()
    } else {
        format_diff_path_with_prefix("a/", git_old, QUOTE_FULLY)
    };
    let new_path = if new_mode == FileMode::ABSENT {
        "/dev/null".to_owned()
    } else {
        format_diff_path_with_prefix("b/", git_new, QUOTE_FULLY)
    };
    writeln!(out, "--- {old_path}")?;
    writeln!(out, "+++ {new_path}")?;
    let old_lines: Vec<&str> = old_content.lines().collect();
    for hunk in &structured.hunks {
        let header = format!(
            "@@ -{} +{} @@",
            format_git_diff_hunk_side(hunk.old_start, hunk.old_lines),
            format_git_diff_hunk_side(hunk.new_start, hunk.new_lines),
        );
        if let Some(ctx) =
            extract_function_context(&header, &old_lines, funcname_matcher, Some(git_old))
        {
            writeln!(out, "{header} {ctx}")?;
        } else {
            writeln!(out, "{header}")?;
        }
        for line in &hunk.lines {
            let prefix = match line.kind {
                StructuredLineKind::Context => ' ',
                StructuredLineKind::Add => '+',
                StructuredLineKind::Del => '-',
            };
            if line.no_newline_at_eof {
                write_structured_line(out, prefix, line)?;
                writeln!(out)?;
                writeln!(out, "\\ No newline at end of file")?;
            } else {
                write_structured_line(out, prefix, line)?;
                writeln!(out)?;
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_diff_entry_patch_from_structured<W: Write>(
    out: &mut W,
    repo: &Repository,
    odb: &Odb,
    entry: &DiffEntry,
    opts: &LogPatchOptions,
    abbrev_cache: &mut OidAbbrevCache,
    is_binary: bool,
    structured: &StructuredFileDiff,
    funcname_attrs: &PatchFuncnameAttrs,
    config: &ConfigSet,
) -> Result<()> {
    write_diff_entry_patch_headers(out, repo, entry, opts, abbrev_cache, is_binary)?;
    let old_mode = entry.old_mode;
    let new_mode = entry.new_mode;
    let git_old = entry
        .old_path
        .as_deref()
        .or(entry.new_path.as_deref())
        .unwrap_or("dev/null");
    let git_new = entry
        .new_path
        .as_deref()
        .or(entry.old_path.as_deref())
        .unwrap_or("dev/null");
    if entry.old_oid == entry.new_oid {
        return Ok(());
    }
    let path = entry.new_path.as_deref().or(entry.old_path.as_deref());
    let path_attrs = DiffPathAttrs::load(repo)?;
    let attrs_ref = Some(path_attrs.as_ref());
    let force_read = is_binary;
    let use_structured = !is_binary
        && !structured.hunks.is_empty()
        && !structured.old_encoding_lossy
        && !structured.new_encoding_lossy;
    if use_structured {
        let old_bytes = read_blob_side(
            odb,
            entry.old_oid,
            old_mode == FileMode::ABSENT,
            path,
            old_mode,
            force_read,
            attrs_ref,
            Some(config),
        )?;
        let old_text = std::str::from_utf8(&old_bytes).map_err(|_| {
            crate::error::Error::Object(ObjectError::Corrupt {
                detail: "blob is not valid UTF-8".into(),
            })
        })?;
        let funcname_matcher = funcname_attrs.matcher_arc_for_path(repo, config, git_new)?;
        write_structured_unified_body(
            out,
            git_old,
            git_new,
            old_mode,
            new_mode,
            structured,
            old_text,
            funcname_matcher.as_deref(),
        )?;
        return Ok(());
    }
    let old_bytes = read_blob_side(
        odb,
        entry.old_oid,
        old_mode == FileMode::ABSENT,
        path,
        old_mode,
        force_read,
        attrs_ref,
        Some(config),
    )?;
    let new_bytes = read_blob_side(
        odb,
        entry.new_oid,
        new_mode == FileMode::ABSENT,
        path,
        new_mode,
        force_read,
        attrs_ref,
        Some(config),
    )?;
    if old_bytes == new_bytes {
        return Ok(());
    }
    if is_binary {
        crate::apply::write_git_binary_patch_sections(out, &old_bytes, &new_bytes)?;
        return Ok(());
    }
    let funcname_matcher = funcname_attrs.matcher_arc_for_path(repo, config, git_new)?;
    write_patch_unified_body_from_bytes(
        out,
        &old_bytes,
        &new_bytes,
        git_old,
        git_new,
        old_mode,
        new_mode,
        opts,
        funcname_matcher.as_deref(),
    )
}

/// Unified hunk body for `git diff --binary`.
#[allow(clippy::too_many_arguments)]
fn write_patch_unified_body_from_bytes<W: Write>(
    out: &mut W,
    old_bytes: &[u8],
    new_bytes: &[u8],
    git_old: &str,
    git_new: &str,
    old_mode: FileMode,
    new_mode: FileMode,
    opts: &LogPatchOptions,
    funcname_matcher: Option<&FuncnameMatcher>,
) -> Result<()> {
    const QUOTE_FULLY: bool = true;
    let byte_oriented = !crate::commit_encoding::is_strict_utf8(old_bytes)
        || !crate::commit_encoding::is_strict_utf8(new_bytes);
    let (old_text, new_text) = if byte_oriented {
        (
            crate::commit_encoding::decode_latin1(old_bytes),
            crate::commit_encoding::decode_latin1(new_bytes),
        )
    } else {
        let old_s = std::str::from_utf8(old_bytes).map_err(|_| {
            crate::error::Error::Object(ObjectError::Corrupt {
                detail: "blob is not valid UTF-8".into(),
            })
        })?;
        let new_s = std::str::from_utf8(new_bytes).map_err(|_| {
            crate::error::Error::Object(ObjectError::Corrupt {
                detail: "blob is not valid UTF-8".into(),
            })
        })?;
        (old_s.to_owned(), new_s.to_owned())
    };
    let old_path = if old_mode == FileMode::ABSENT {
        "/dev/null".to_owned()
    } else {
        git_old.to_owned()
    };
    let new_path = if new_mode == FileMode::ABSENT {
        "/dev/null".to_owned()
    } else {
        git_new.to_owned()
    };
    let d = &opts.diff;
    if byte_oriented {
        let mut patch_buf = Vec::new();
        super::write_unified_diff_from_diff_options(
            &mut patch_buf,
            &old_text,
            &new_text,
            &old_path,
            &new_path,
            "a/",
            "b/",
            funcname_matcher,
            d,
            QUOTE_FULLY,
        )?;
        let patch_str = std::str::from_utf8(&patch_buf).map_err(|_| {
            crate::error::Error::Object(ObjectError::Corrupt {
                detail: "patch re-encoding failed".into(),
            })
        })?;
        out.write_all(&crate::commit_encoding::encode_latin1_lossy(patch_str))?;
    } else {
        super::write_unified_diff_from_diff_options(
            out,
            &old_text,
            &new_text,
            &old_path,
            &new_path,
            "a/",
            "b/",
            funcname_matcher,
            d,
            QUOTE_FULLY,
        )?;
    }
    Ok(())
}

fn effective_log_patch_options(
    repo: &Repository,
    opts: &LogPatchOptions,
) -> Result<LogPatchOptions> {
    let config = repo.config().snapshot()?.clone();
    let mut out = opts.clone();
    out.abbrev_len = resolve_core_abbrev_len(&config, repo.odb())?;
    Ok(out)
}

/// Write one commit in `git log -p --no-color --format=%H` shape (no patch for merges).
///
/// # Errors
///
/// Propagates ODB read, tree diff, and I/O errors.
pub fn write_commit_log_patch<W: Write>(
    repo: &Repository,
    out: &mut W,
    oid: &ObjectId,
    opts: &LogPatchOptions,
) -> Result<()> {
    let odb = repo.odb();
    let raw = odb.read(oid)?;
    let commit = parse_commit(&raw.data)?;
    let parent_ctx = crate::shallow::EffectiveCommitParents::load(repo);
    let parent_tree = parent_tree_for_commit(repo, &parent_ctx, oid, &commit, None)?;
    let opts = effective_log_patch_options(repo, opts)?;
    let mut abbrev_cache = OidAbbrevCache::new(opts.abbrev_len);
    write_parsed_commit_log_patch(
        out,
        repo,
        odb,
        oid,
        &commit,
        parent_tree,
        &parent_ctx,
        &opts,
        &mut abbrev_cache,
    )
}

/// Like [`write_commit_log_patch`] for many commits (avoids re-reading parent commits).
///
/// With [`LogPatchCommitHeader::Full`] a blank line separates consecutive commits, as in
/// `git log -p`; [`LogPatchCommitHeader::FormatPercentH`] writes none, as in
/// `git log -p --format=%H`.
///
/// # Errors
///
/// Propagates ODB read, tree diff, and I/O errors.
pub fn write_commits_log_patch<W: Write>(
    repo: &Repository,
    out: &mut W,
    oids: &[ObjectId],
    opts: &LogPatchOptions,
) -> Result<()> {
    if oids.is_empty() {
        return Ok(());
    }
    let odb = repo.odb();
    let mut trees_by_commit: HashMap<ObjectId, ObjectId> = HashMap::with_capacity(oids.len());
    let mut parsed: Vec<(ObjectId, CommitData)> = Vec::with_capacity(oids.len());
    for oid in oids {
        let raw = odb.read(oid)?;
        let commit = parse_commit(&raw.data)?;
        trees_by_commit.insert(*oid, commit.tree);
        parsed.push((*oid, commit));
    }
    let opts = effective_log_patch_options(repo, opts)?;
    let parent_ctx = crate::shallow::EffectiveCommitParents::load(repo);
    let mut abbrev_cache = OidAbbrevCache::new(opts.abbrev_len);
    for (i, (oid, commit)) in parsed.iter().enumerate() {
        if i > 0 && opts.commit_header == LogPatchCommitHeader::Full {
            writeln!(out)?;
        }
        let parent_tree =
            parent_tree_for_commit(repo, &parent_ctx, oid, commit, Some(&trees_by_commit))?;
        write_parsed_commit_log_patch(
            out,
            repo,
            odb,
            oid,
            commit,
            parent_tree,
            &parent_ctx,
            &opts,
            &mut abbrev_cache,
        )?;
    }
    Ok(())
}

fn parent_tree_for_commit(
    repo: &Repository,
    parent_ctx: &crate::shallow::EffectiveCommitParents,
    commit_oid: &ObjectId,
    commit: &CommitData,
    trees_by_commit: Option<&HashMap<ObjectId, ObjectId>>,
) -> Result<Option<ObjectId>> {
    let effective_parents = parent_ctx.for_commit(*commit_oid, &commit.parents);
    if effective_parents.is_empty() {
        return Ok(None);
    }
    let parent = effective_parents[0];
    let odb = repo.odb();
    if let Some(map) = trees_by_commit {
        if let Some(tree) = map.get(&parent) {
            return Ok(Some(*tree));
        }
    }
    let parent_raw = odb.read(&parent)?;
    Ok(Some(parse_commit(&parent_raw.data)?.tree))
}

fn abbrev_for_index_line(
    cache: &mut OidAbbrevCache,
    repo: &Repository,
    oid: &ObjectId,
    min_len: usize,
) -> Result<String> {
    if *oid == zero_oid() {
        return Ok(abbrev_hex(oid, min_len));
    }
    cache.abbrev(repo, oid)
}

fn abbrev_index_pair(
    cache: &mut OidAbbrevCache,
    repo: &Repository,
    old_oid: &ObjectId,
    new_oid: &ObjectId,
    min_len: usize,
) -> Result<(String, String)> {
    let old = abbrev_for_index_line(cache, repo, old_oid, min_len)?;
    let new = abbrev_for_index_line(cache, repo, new_oid, min_len)?;
    let len = old.len().max(new.len());
    let pad = |oid: &ObjectId, abbrev: String| {
        if abbrev.len() >= len {
            return abbrev;
        }
        let hex = oid.to_hex();
        hex[..len.min(hex.len())].to_string()
    };
    Ok((pad(old_oid, old), pad(new_oid, new)))
}

#[allow(clippy::too_many_arguments)]
fn write_parsed_commit_log_patch<W: Write>(
    out: &mut W,
    repo: &Repository,
    odb: &Odb,
    oid: &ObjectId,
    commit: &CommitData,
    _parent_tree: Option<ObjectId>,
    parent_ctx: &crate::shallow::EffectiveCommitParents,
    opts: &LogPatchOptions,
    abbrev_cache: &mut OidAbbrevCache,
) -> Result<()> {
    let effective_parents = parent_ctx.for_commit(*oid, &commit.parents);
    let is_merge = effective_parents.len() > 1;
    let omit_merge_patch = is_merge && opts.diff_merges == DiffMerges::Combined;
    match opts.commit_header {
        LogPatchCommitHeader::Full => {
            writeln!(out, "commit {oid}")?;
            if is_merge {
                let mut parts = Vec::with_capacity(effective_parents.len());
                for parent in &effective_parents {
                    parts.push(abbrev_for_index_line(
                        abbrev_cache,
                        repo,
                        parent,
                        opts.abbrev_len,
                    )?);
                }
                writeln!(out, "Merge: {}", parts.join(" "))?;
            }
            write_commit_header_and_message(out, &commit.author, &commit.message)?;
            if omit_merge_patch {
                return Ok(());
            }
            writeln!(out)?;
        }
        LogPatchCommitHeader::FormatPercentH => {
            writeln!(out, "{oid}")?;
            if omit_merge_patch {
                return Ok(());
            }
            writeln!(out)?;
        }
    }
    let config = repo.config().snapshot()?.clone();
    let thread_policy = repo.thread_policy();
    let entries = commit_first_parent_diff_entries(
        repo,
        oid,
        commit,
        opts.pathspec.specs(),
        &config,
        &thread_policy,
    )?;
    let funcname_attrs = PatchFuncnameAttrs::load_for_commit_tree(repo, &commit.tree)?;
    for entry in entries {
        write_diff_entry_patch(
            out,
            repo,
            odb,
            &entry,
            opts,
            abbrev_cache,
            &funcname_attrs,
            opts.binary_format,
            &config,
        )?;
    }
    Ok(())
}

/// Write commit header (author, date, indented message) after the `commit` line.
pub(crate) fn write_commit_header_and_message<W: Write>(
    out: &mut W,
    author_ident: &str,
    message: &str,
) -> Result<()> {
    writeln!(out, "Author: {}", format_ident_display(author_ident))?;
    writeln!(out, "Date:   {}", format_log_date(author_ident))?;
    writeln!(out)?;
    for line in message.lines() {
        writeln!(out, "    {line}")?;
    }
    Ok(())
}

fn format_ident_display(ident: &str) -> String {
    let name = ident.find('<').map_or(ident.trim(), |i| ident[..i].trim());
    let email = ident
        .find('<')
        .and_then(|start| ident.find('>').map(|end| &ident[start..=end]))
        .unwrap_or("");
    format!("{name} {email}")
}

fn format_log_date(ident: &str) -> String {
    let parts: Vec<&str> = ident.rsplitn(3, ' ').collect();
    if parts.len() < 2 {
        return String::new();
    }
    let ts_str = parts[1];
    let offset_str = parts[0];
    let Ok(ts) = ts_str.parse::<i64>() else {
        return format!("{ts_str} {offset_str}");
    };
    let tz_bytes = offset_str.as_bytes();
    let tz_secs: i64 = if tz_bytes.len() >= 5 {
        let sign = if tz_bytes[0] == b'-' { -1 } else { 1 };
        let h: i64 = offset_str[1..3].parse().unwrap_or(0);
        let m: i64 = offset_str[3..5].parse().unwrap_or(0);
        sign * (h * 3600 + m * 60)
    } else {
        0
    };
    let adjusted = ts + tz_secs;
    let dt = time::OffsetDateTime::from_unix_timestamp(adjusted)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    let weekday = match dt.weekday() {
        time::Weekday::Monday => "Mon",
        time::Weekday::Tuesday => "Tue",
        time::Weekday::Wednesday => "Wed",
        time::Weekday::Thursday => "Thu",
        time::Weekday::Friday => "Fri",
        time::Weekday::Saturday => "Sat",
        time::Weekday::Sunday => "Sun",
    };
    let month = match dt.month() {
        time::Month::January => "Jan",
        time::Month::February => "Feb",
        time::Month::March => "Mar",
        time::Month::April => "Apr",
        time::Month::May => "May",
        time::Month::June => "Jun",
        time::Month::July => "Jul",
        time::Month::August => "Aug",
        time::Month::September => "Sep",
        time::Month::October => "Oct",
        time::Month::November => "Nov",
        time::Month::December => "Dec",
    };
    format!(
        "{weekday} {month} {} {:02}:{:02}:{:02} {} {offset_str}",
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
        dt.year()
    )
}

/// Write the `diff --git` header and unified body for one [`DiffEntry`].
///
/// # Errors
///
/// Propagates ODB reads and I/O errors.
#[cfg(test)]
pub(crate) fn write_diff_entry_log_patch<W: Write>(
    out: &mut W,
    repo: &Repository,
    odb: &Odb,
    entry: &DiffEntry,
    opts: &LogPatchOptions,
) -> Result<()> {
    let config = repo.config().snapshot()?.clone();
    let mut abbrev_cache = OidAbbrevCache::new(opts.abbrev_len);
    let funcname_attrs = PatchFuncnameAttrs::load_for_diff(repo)?;
    write_diff_entry_patch(
        out,
        repo,
        odb,
        entry,
        opts,
        &mut abbrev_cache,
        &funcname_attrs,
        opts.binary_format,
        &config,
    )
}

fn index_oid_full(oid: &ObjectId) -> String {
    oid.to_hex()
}

#[allow(clippy::too_many_arguments)]
fn write_diff_entry_patch_headers<W: Write>(
    out: &mut W,
    repo: &Repository,
    entry: &DiffEntry,
    opts: &LogPatchOptions,
    abbrev_cache: &mut OidAbbrevCache,
    index_full_oid: bool,
) -> Result<()> {
    let git_old = entry
        .old_path
        .as_deref()
        .or(entry.new_path.as_deref())
        .unwrap_or("dev/null");
    let git_new = entry
        .new_path
        .as_deref()
        .or(entry.old_path.as_deref())
        .unwrap_or("dev/null");
    const QUOTE_FULLY: bool = true;
    writeln!(
        out,
        "diff --git {} {}",
        format_diff_path_with_prefix("a/", git_old, QUOTE_FULLY),
        format_diff_path_with_prefix("b/", git_new, QUOTE_FULLY)
    )?;

    let old_mode = entry.old_mode;
    let new_mode = entry.new_mode;

    if old_mode == FileMode::ABSENT {
        writeln!(out, "new file mode {}", entry.new_mode)?;
    } else if new_mode == FileMode::ABSENT {
        writeln!(out, "deleted file mode {}", entry.old_mode)?;
    }

    match entry.status {
        DiffStatus::Renamed => {
            writeln!(out, "similarity index {}%", entry.score.unwrap_or(100))?;
            if let Some(path) = &entry.old_path {
                writeln!(out, "rename from {path}")?;
            }
            if let Some(path) = &entry.new_path {
                writeln!(out, "rename to {path}")?;
            }
        }
        DiffStatus::Copied => {
            writeln!(out, "similarity index {}%", entry.score.unwrap_or(100))?;
            if let Some(path) = &entry.old_path {
                writeln!(out, "copy from {path}")?;
            }
            if let Some(path) = &entry.new_path {
                writeln!(out, "copy to {path}")?;
            }
        }
        _ if old_mode != FileMode::ABSENT
            && new_mode != FileMode::ABSENT
            && old_mode != new_mode =>
        {
            writeln!(out, "old mode {}", entry.old_mode)?;
            writeln!(out, "new mode {}", entry.new_mode)?;
        }
        _ => {}
    }

    if entry.old_oid != entry.new_oid {
        let index_mode = if new_mode != FileMode::ABSENT {
            entry.new_mode
        } else {
            entry.old_mode
        };
        let mut index_pair = |old: &ObjectId, new: &ObjectId| -> Result<(String, String)> {
            if index_full_oid {
                Ok((index_oid_full(old), index_oid_full(new)))
            } else {
                abbrev_index_pair(abbrev_cache, repo, old, new, opts.abbrev_len)
            }
        };
        match entry.status {
            DiffStatus::Added => {
                let (old_a, new_a) = index_pair(&zero_oid(), &entry.new_oid)?;
                writeln!(out, "index {old_a}..{new_a}")?;
            }
            DiffStatus::Deleted => {
                let (old_a, new_a) = index_pair(&entry.old_oid, &zero_oid())?;
                writeln!(out, "index {old_a}..{new_a}")?;
            }
            DiffStatus::Renamed | DiffStatus::Copied => {
                let (old_a, new_a) = index_pair(&entry.old_oid, &entry.new_oid)?;
                writeln!(out, "index {old_a}..{new_a}")?;
            }
            _ => {
                let (old_a, new_a) = index_pair(&entry.old_oid, &entry.new_oid)?;
                writeln!(out, "index {old_a}..{new_a} {index_mode}")?;
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_diff_entry_patch<W: Write>(
    out: &mut W,
    repo: &Repository,
    odb: &Odb,
    entry: &DiffEntry,
    opts: &LogPatchOptions,
    abbrev_cache: &mut OidAbbrevCache,
    funcname_attrs: &PatchFuncnameAttrs,
    binary_format: LogPatchBinaryFormat,
    config: &ConfigSet,
) -> Result<()> {
    let old_mode = entry.old_mode;
    let new_mode = entry.new_mode;
    let path = entry.new_path.as_deref().or(entry.old_path.as_deref());
    let force_read = binary_format == LogPatchBinaryFormat::GitApplyBinaryPatch;
    let path_attrs = DiffPathAttrs::load(repo)?;
    let (old_bytes, old_bin) = load_patch_blob_side(
        odb,
        entry.old_oid,
        old_mode == FileMode::ABSENT,
        path,
        old_mode,
        force_read,
        Some(path_attrs.as_ref()),
        Some(config),
    )?;
    let (new_bytes, new_bin) = load_patch_blob_side(
        odb,
        entry.new_oid,
        new_mode == FileMode::ABSENT,
        path,
        new_mode,
        force_read,
        Some(path_attrs.as_ref()),
        Some(config),
    )?;
    write_diff_entry_patch_with_resolved_bytes(
        out,
        repo,
        entry,
        opts,
        abbrev_cache,
        binary_format,
        config,
        old_bin || new_bin,
        &old_bytes,
        &new_bytes,
        funcname_attrs,
    )
}

#[allow(clippy::too_many_arguments)]
fn write_diff_entry_patch_with_resolved_bytes<W: Write>(
    out: &mut W,
    repo: &Repository,
    entry: &DiffEntry,
    opts: &LogPatchOptions,
    abbrev_cache: &mut OidAbbrevCache,
    binary_format: LogPatchBinaryFormat,
    config: &ConfigSet,
    side_known_binary: bool,
    old_bytes: &[u8],
    new_bytes: &[u8],
    funcname_attrs: &PatchFuncnameAttrs,
) -> Result<()> {
    const QUOTE_FULLY: bool = true;
    let git_old = entry
        .old_path
        .as_deref()
        .or(entry.new_path.as_deref())
        .unwrap_or("dev/null");
    let git_new = entry
        .new_path
        .as_deref()
        .or(entry.old_path.as_deref())
        .unwrap_or("dev/null");
    let old_mode = entry.old_mode;
    let new_mode = entry.new_mode;
    let git_path = entry
        .new_path
        .as_deref()
        .or(entry.old_path.as_deref())
        .unwrap_or("");
    let content_binary = merge_file::is_binary(old_bytes) || merge_file::is_binary(new_bytes);
    let is_binary = side_known_binary
        || funcname_attrs.path_diff_forces_binary(git_path)
        || (content_binary && !funcname_attrs.path_diff_forces_text(git_path));
    let index_full_oid = is_binary && binary_format == LogPatchBinaryFormat::GitApplyBinaryPatch;
    write_diff_entry_patch_headers(out, repo, entry, opts, abbrev_cache, index_full_oid)?;

    if old_bytes == new_bytes && entry.old_oid == entry.new_oid {
        return Ok(());
    }

    if is_binary {
        match binary_format {
            LogPatchBinaryFormat::LogShortMessage => {
                let old_side = if old_mode == FileMode::ABSENT {
                    "/dev/null".to_owned()
                } else {
                    format_diff_path_with_prefix("a/", git_old, QUOTE_FULLY)
                };
                let new_side = if new_mode == FileMode::ABSENT {
                    "/dev/null".to_owned()
                } else {
                    format_diff_path_with_prefix("b/", git_new, QUOTE_FULLY)
                };
                writeln!(out, "Binary files {old_side} and {new_side} differ")?;
            }
            LogPatchBinaryFormat::GitApplyBinaryPatch => {
                crate::apply::write_git_binary_patch_sections(out, old_bytes, new_bytes)?;
            }
        }
        return Ok(());
    }

    let funcname_matcher = funcname_attrs.matcher_arc_for_path(repo, config, git_new)?;
    let funcname_ref = funcname_matcher.as_deref();
    if binary_format == LogPatchBinaryFormat::GitApplyBinaryPatch {
        return write_patch_unified_body_from_bytes(
            out,
            old_bytes,
            new_bytes,
            git_old,
            git_new,
            old_mode,
            new_mode,
            opts,
            funcname_ref,
        );
    }
    let byte_oriented = !crate::commit_encoding::is_strict_utf8(old_bytes)
        || !crate::commit_encoding::is_strict_utf8(new_bytes);
    let (old_text, new_text) = if byte_oriented {
        (
            crate::commit_encoding::decode_latin1(old_bytes),
            crate::commit_encoding::decode_latin1(new_bytes),
        )
    } else {
        let old_s = std::str::from_utf8(old_bytes).map_err(|_| {
            crate::error::Error::Object(ObjectError::Corrupt {
                detail: "blob is not valid UTF-8".into(),
            })
        })?;
        let new_s = std::str::from_utf8(new_bytes).map_err(|_| {
            crate::error::Error::Object(ObjectError::Corrupt {
                detail: "blob is not valid UTF-8".into(),
            })
        })?;
        (old_s.to_owned(), new_s.to_owned())
    };
    let old_path = if old_mode == FileMode::ABSENT {
        "/dev/null".to_owned()
    } else {
        git_old.to_owned()
    };
    let new_path = if new_mode == FileMode::ABSENT {
        "/dev/null".to_owned()
    } else {
        git_new.to_owned()
    };
    let d = &opts.diff;
    if byte_oriented {
        let mut patch_buf = Vec::new();
        super::write_unified_diff_from_diff_options(
            &mut patch_buf,
            &old_text,
            &new_text,
            &old_path,
            &new_path,
            "a/",
            "b/",
            funcname_ref,
            d,
            QUOTE_FULLY,
        )?;
        let patch_str = std::str::from_utf8(&patch_buf).map_err(|_| {
            crate::error::Error::Object(ObjectError::Corrupt {
                detail: "patch re-encoding failed".into(),
            })
        })?;
        out.write_all(&crate::commit_encoding::encode_latin1_lossy(patch_str))?;
    } else {
        super::write_unified_diff_from_diff_options(
            out,
            &old_text,
            &new_text,
            &old_path,
            &new_path,
            "a/",
            "b/",
            funcname_ref,
            d,
            QUOTE_FULLY,
        )?;
    }
    Ok(())
}

/// Where [`write_patch_resolved`] takes the content of one side of a file.
///
/// Pass [`PatchSide::Bytes`] for content already in memory. A caller that skipped loading
/// a side (diff collection usually drops binary content, which structured hunks never use)
/// names where the side lives instead, and the writer reads it only while rendering that
/// file. A side whose mode in [`PatchResolvedSide::entry`] is `000000` is empty whatever
/// variant is given.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PatchSide {
    /// Content the caller already loaded, in repository form.
    Bytes(Vec<u8>),
    /// The blob named by this side's id in [`PatchResolvedSide::entry`], read from the
    /// object database.
    Blob,
    /// The work-tree file at this side's path, converted to repository form the way
    /// `git add` would (clean filters, `.gitattributes` and line-ending rules).
    Worktree,
}

/// One file for [`write_patch_resolved`]: diff metadata plus where each side's content is.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PatchResolvedSide {
    /// Tree diff metadata (paths, modes, ids, status).
    pub entry: DiffEntry,
    /// Old side content.
    pub old: PatchSide,
    /// New side content.
    pub new: PatchSide,
}

impl PatchResolvedSide {
    /// Creates a [`PatchResolvedSide`] from its required fields.
    ///
    /// # Parameters
    ///
    /// - `entry`: tree diff metadata (paths, modes, ids, status).
    /// - `old`: old side content.
    /// - `new`: new side content.
    #[must_use]
    pub fn new(entry: DiffEntry, old: PatchSide, new: PatchSide) -> Self {
        Self { entry, old, new }
    }

    /// Sets [`entry`](Self::entry).
    #[must_use]
    pub fn with_entry(mut self, entry: DiffEntry) -> Self {
        self.entry = entry;
        self
    }

    /// Sets [`old`](Self::old).
    #[must_use]
    pub fn with_old(mut self, old: PatchSide) -> Self {
        self.old = old;
        self
    }

    /// Sets [`new`](Self::new).
    #[must_use]
    pub fn with_new(mut self, new: PatchSide) -> Self {
        self.new = new;
        self
    }
}

/// Write `git diff --binary`-compatible patch text for files whose sides may live in memory,
/// the object database, or the work tree (index and work-tree diffs).
///
/// Binary files are written as `GIT binary patch` sections. The `index` line carries abbreviated
/// blob ids for the content actually written: [`PatchSide::Blob`] keeps the entry oid,
/// [`PatchSide::Bytes`] and [`PatchSide::Worktree`] are hashed at render time (no ODB write),
/// gitlinks keep their commit oids, and absent sides stay zero. Work-tree diffs often arrive
/// with a zero new oid even for text files; filling ids here keeps `git apply --3way` usable.
///
/// # Parameters
///
/// - `repo`: repository for objects, config, and (for [`PatchSide::Worktree`]) the work tree
///   and index.
/// - `files`: files to write, in output order.
/// - `opts`: hunk and abbreviation settings.
/// - `out`: destination for patch bytes.
///
/// # Errors
///
/// Returns [`RepositoryError::RequiresWorkTree`](RepositoryError::RequiresWorkTree) when a
/// [`PatchSide::Worktree`] side is requested in a bare repository, and propagates index, ODB,
/// work-tree, hashing and I/O errors.
pub fn write_patch_resolved<W: Write>(
    repo: &Repository,
    files: &[PatchResolvedSide],
    opts: &PatchTextOptions,
    out: &mut W,
) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let config = repo.config().snapshot()?.clone();
    let funcname_attrs = PatchFuncnameAttrs::load_for_diff(repo)?;
    let thread_policy = repo.thread_policy();
    let log_opts = LogPatchOptions {
        diff: opts.diff.clone(),
        abbrev_len: opts.abbrev_len,
        commit_header: LogPatchCommitHeader::FormatPercentH,
        binary_format: LogPatchBinaryFormat::GitApplyBinaryPatch,
        pathspec: crate::pathspec::Pathspec::entire_tree(
            crate::pathspec::PathspecGlobalFlags::default(),
        ),
        diff_merges: DiffMerges::FirstParent,
    };
    let mut abbrev_cache = OidAbbrevCache::new(opts.abbrev_len);
    let mut worktree = None;
    for file in files {
        let old = resolve_patch_side(repo, file, EntrySide::Old, &mut worktree)?;
        let new = resolve_patch_side(repo, file, EntrySide::New, &mut worktree)?;
        let entry = entry_with_content_ids(repo, file, &old, &new)?;
        abbrev_cache.warm_for_patch_batch(
            repo,
            [entry.old_oid, entry.new_oid],
            &thread_policy,
            &config,
        )?;
        write_diff_entry_patch_with_resolved_bytes(
            out,
            repo,
            &entry,
            &log_opts,
            &mut abbrev_cache,
            LogPatchBinaryFormat::GitApplyBinaryPatch,
            &config,
            false,
            &old,
            &new,
            &funcname_attrs,
        )?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum EntrySide {
    Old,
    New,
}

impl EntrySide {
    fn of(self, file: &PatchResolvedSide) -> (&PatchSide, FileMode, ObjectId) {
        let e = &file.entry;
        match self {
            Self::Old => (&file.old, e.old_mode, e.old_oid),
            Self::New => (&file.new, e.new_mode, e.new_oid),
        }
    }

    fn path(self, entry: &DiffEntry) -> &str {
        match self {
            Self::Old => entry.old_path.as_deref().unwrap_or_else(|| entry.path()),
            Self::New => entry.path(),
        }
    }
}

/// Index and attribute rules for reading [`PatchSide::Worktree`] sides, loaded on first use.
struct WorktreeSideReader<'r> {
    work_tree: &'r std::path::Path,
    git_dir: &'r std::path::Path,
    index: Index,
    rules: WorktreeRules,
}

impl<'r> WorktreeSideReader<'r> {
    fn open(repo: &'r Repository) -> Result<Self> {
        let work_tree = repo.work_tree().ok_or(RepositoryError::RequiresWorkTree)?;
        let index = repo.load_index()?;
        let rules = WorktreeRules::from_repository(repo, &index)?;
        Ok(Self {
            work_tree,
            git_dir: repo.git_dir(),
            index,
            rules,
        })
    }

    fn read(&self, odb: &Odb, path: &str, mode: FileMode) -> Result<Vec<u8>> {
        let index_entry = self.index.get(&crate::repo_relpath::storage_bytes(path), 0);
        Ok(load_worktree_side_for_diff(
            odb,
            self.work_tree,
            path,
            mode,
            self.rules.config(),
            index_entry,
            Some(&self.rules),
            true,
            None,
            Some(self.git_dir),
        )?
        .0
        .data)
    }
}

fn resolve_patch_side<'f, 'r>(
    repo: &'r Repository,
    file: &'f PatchResolvedSide,
    side: EntrySide,
    worktree: &mut Option<WorktreeSideReader<'r>>,
) -> Result<Cow<'f, [u8]>> {
    let (source, mode, oid) = side.of(file);
    if mode.is_absent() {
        return Ok(Cow::Borrowed(&[]));
    }
    match source {
        PatchSide::Bytes(bytes) => Ok(Cow::Borrowed(bytes)),
        PatchSide::Blob => {
            let path_attrs = DiffPathAttrs::load(repo)?;
            let config = repo.config().snapshot()?;
            Ok(Cow::Owned(read_blob_side(
                repo.odb(),
                oid,
                false,
                Some(side.path(&file.entry)),
                mode,
                true,
                Some(path_attrs.as_ref()),
                Some(config.as_ref()),
            )?))
        }
        PatchSide::Worktree => {
            let reader = match worktree {
                Some(reader) => reader,
                None => worktree.insert(WorktreeSideReader::open(repo)?),
            };
            Ok(Cow::Owned(reader.read(
                repo.odb(),
                side.path(&file.entry),
                mode,
            )?))
        }
    }
}

/// `file.entry` with each present side's id set to the id of the content being written.
fn entry_with_content_ids(
    repo: &Repository,
    file: &PatchResolvedSide,
    old: &[u8],
    new: &[u8],
) -> Result<DiffEntry> {
    let content_id = |side: EntrySide, bytes: &[u8]| -> Result<ObjectId> {
        let (source, mode, oid) = side.of(file);
        if mode.is_absent() {
            return Ok(zero_oid());
        }
        if mode.is_gitlink() {
            return Ok(oid);
        }
        match source {
            PatchSide::Blob => Ok(oid),
            PatchSide::Bytes(_) | PatchSide::Worktree => {
                repo.odb().hash_algo().hash_object(ObjectKind::Blob, bytes)
            }
        }
    };
    let mut entry = file.entry.clone();
    entry.old_oid = content_id(EntrySide::Old, old)?;
    entry.new_oid = content_id(EntrySide::New, new)?;
    Ok(entry)
}

#[allow(clippy::too_many_arguments)]
fn load_patch_blob_side(
    odb: &Odb,
    oid: ObjectId,
    is_missing: bool,
    path: Option<&str>,
    mode: FileMode,
    force_read_content: bool,
    path_attrs: Option<&DiffPathAttrs>,
    classify_config: Option<&ConfigSet>,
) -> Result<(Vec<u8>, bool)> {
    if is_missing || oid == zero_oid() || oid == empty_blob_oid() {
        return Ok((Vec::new(), false));
    }
    let (side, binary) = load_odb_blob_side_for_diff(
        odb,
        &oid,
        path,
        mode,
        force_read_content,
        path_attrs,
        classify_config,
    )?;
    Ok((side.data, binary))
}

#[allow(clippy::too_many_arguments)]
fn read_blob_side(
    odb: &Odb,
    oid: ObjectId,
    is_missing: bool,
    path: Option<&str>,
    mode: FileMode,
    force_read_content: bool,
    path_attrs: Option<&DiffPathAttrs>,
    classify_config: Option<&ConfigSet>,
) -> Result<Vec<u8>> {
    Ok(load_patch_blob_side(
        odb,
        oid,
        is_missing,
        path,
        mode,
        force_read_content,
        path_attrs,
        classify_config,
    )?
    .0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    use crate::hash::hash_object;
    use crate::objects::HashAlgo;

    #[test]
    fn log_short_message_skips_big_blob_reads() -> Result<()> {
        let dir = tempfile::tempdir().expect("tempdir");
        let (repo, _) = Repository::init(dir.path(), &crate::repo::InitOptions::default())?;
        std::fs::write(
            repo.git_dir().join("config"),
            "[core]\n\tbigFileThreshold = 4k\n",
        )?;
        let odb = repo.odb();
        let old = odb.write(ObjectKind::Blob, &vec![b'o'; 5000])?;
        let new = odb.write(ObjectKind::Blob, &vec![b'n'; 5001])?;
        let entry = DiffEntry {
            status: DiffStatus::Modified,
            old_path: Some("asset.bin".into()),
            new_path: Some("asset.bin".into()),
            old_oid: old,
            new_oid: new,
            old_mode: FileMode::REGULAR,
            new_mode: FileMode::REGULAR,
            score: None,
        };
        let metrics = odb.hot_path_metrics();
        metrics.reset_blob_content_reads();
        metrics.set_blob_counting(true);
        let mut out = Cursor::new(Vec::new());
        let mut opts = LogPatchOptions::git_default(&ConfigSet::default());
        opts.binary_format = LogPatchBinaryFormat::LogShortMessage;
        write_diff_entry_log_patch(&mut out, &repo, odb, &entry, &opts)?;
        metrics.set_blob_counting(false);
        let text = String::from_utf8(out.into_inner()).expect("utf-8");
        assert!(text.contains("Binary files"));
        assert_eq!(metrics.blob_content_reads(), 0);
        Ok(())
    }

    #[test]
    fn copied_diff_emits_copy_headers() -> Result<()> {
        let blob_oid = hash_object(HashAlgo::Sha1, ObjectKind::Blob, b"x").expect("hash");
        let entry = DiffEntry {
            status: DiffStatus::Copied,
            old_path: Some("src/a.txt".into()),
            new_path: Some("dst/b.txt".into()),
            old_oid: blob_oid,
            new_oid: blob_oid,
            old_mode: FileMode::REGULAR,
            new_mode: FileMode::REGULAR,
            score: Some(100),
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let (repo, _) = Repository::init(dir.path(), &crate::repo::InitOptions::default())?;
        repo.odb().write(ObjectKind::Blob, b"x")?;
        let mut out = Cursor::new(Vec::new());
        let opts = LogPatchOptions::git_default(&ConfigSet::default());
        write_diff_entry_log_patch(&mut out, &repo, repo.odb(), &entry, &opts)?;
        let text = String::from_utf8(out.into_inner()).expect("utf-8");
        assert!(text.contains("copy from src/a.txt"));
        assert!(text.contains("copy to dst/b.txt"));
        assert!(!text.contains("rename from"));
        Ok(())
    }

    #[test]
    fn write_patch_resolved_index_line_hashes_text_bytes_when_new_oid_zero() -> Result<()> {
        let dir = tempfile::tempdir().expect("tempdir");
        let (repo, _) = Repository::init(dir.path(), &crate::repo::InitOptions::default())?;
        let old_oid = repo.odb().write(ObjectKind::Blob, b"one\n")?;
        let new_bytes = b"one\ntwo\n".to_vec();
        let new_oid = repo
            .odb()
            .hash_algo()
            .hash_object(ObjectKind::Blob, &new_bytes)?;
        let files = [PatchResolvedSide {
            entry: DiffEntry {
                status: DiffStatus::Modified,
                old_path: Some("t.txt".into()),
                new_path: Some("t.txt".into()),
                old_oid,
                new_oid: zero_oid(),
                old_mode: FileMode::REGULAR,
                new_mode: FileMode::REGULAR,
                score: None,
            },
            old: PatchSide::Bytes(b"one\n".to_vec()),
            new: PatchSide::Bytes(new_bytes),
        }];
        let opts = PatchTextOptions::from_repo(&repo, DiffOptions::default())?;
        let mut out = Cursor::new(Vec::new());
        write_patch_resolved(&repo, &files, &opts, &mut out)?;
        let text = String::from_utf8(out.into_inner()).expect("utf-8");
        assert!(
            !text.contains("..0000000 100644"),
            "must not emit placeholder new oid:\n{text}"
        );
        assert!(
            text.contains(&format!("..{} 100644", &new_oid.to_hex()[..7])),
            "index line must abbreviate hashed postimage:\n{text}"
        );
        Ok(())
    }

    #[test]
    fn write_patch_resolved_gitlink_index_line_keeps_commit_ids() -> Result<()> {
        let dir = tempfile::tempdir().expect("tempdir");
        let (repo, _) = Repository::init(dir.path(), &crate::repo::InitOptions::default())?;
        let old_commit =
            ObjectId::from_hex("1111111111111111111111111111111111111111").expect("oid");
        let new_commit =
            ObjectId::from_hex("2222222222222222222222222222222222222222").expect("oid");
        let files = [PatchResolvedSide {
            entry: DiffEntry {
                status: DiffStatus::Modified,
                old_path: Some("sub".into()),
                new_path: Some("sub".into()),
                old_oid: old_commit,
                new_oid: new_commit,
                old_mode: FileMode::GITLINK,
                new_mode: FileMode::GITLINK,
                score: None,
            },
            old: PatchSide::Bytes(format!("Subproject commit {}\n", old_commit.to_hex()).into()),
            new: PatchSide::Bytes(format!("Subproject commit {}\n", new_commit.to_hex()).into()),
        }];
        let opts = PatchTextOptions::from_repo(&repo, DiffOptions::default())?;
        let mut out = Cursor::new(Vec::new());
        write_patch_resolved(&repo, &files, &opts, &mut out)?;
        let text = String::from_utf8(out.into_inner()).expect("utf-8");
        assert!(
            text.contains(&format!(
                "index {}..{} 160000",
                &old_commit.to_hex()[..7],
                &new_commit.to_hex()[..7]
            )),
            "gitlink index line must keep commit oids:\n{text}"
        );
        Ok(())
    }
}
