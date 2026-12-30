//! Diff target selection and [`FileDiff`] assembly for porcelain and the CLI.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use thiserror::Error;

use crate::config::ConfigSet;
use crate::diff::changes::{
    load_changes, load_object_changes, pathspec_restrict_paths_for_scan, staged_entries_in,
    unstaged_entries_in, worktree_entries_in, FileChange, WorktreeSide,
};
use crate::diff::detail::LineStat;
use crate::diff::funcname_attrs::PatchFuncnameAttrs;
use crate::diff::structured::StructuredHunk;
use crate::diff::{
    apply_diff_filter, sort_entries_by_path, tree_diff_structured_parallel, DiffEntry, DiffOptions,
    DiffStatus, TreeDiffStructured,
};
use crate::error::{DiffError, Error, PathspecResolveError, Result};
use crate::index::Index;
use crate::objects::FileMode;
use crate::objects::ObjectId;
use crate::parallel::{par_map, ParallelOp, ThreadPolicy};
use crate::pathspec::resolve_pathspec;
use crate::pathspec::{
    exact_literal_pathspec_set, Pathspec, PathspecGlobalFlags, PathspecMatchContext,
    PathspecMatcher,
};
use crate::porcelain::pathspec_match::{
    ensure_pathspec_matches_known_in_repository, pathspec_matches_known_in_repository,
};
use crate::repo::Repository;
use crate::repo::RepositoryError;
use crate::rev_parse::peel_tags_to_commit;
use crate::revwalk::merge_base::merge_base_for_diff_two_commits;
use crate::revwalk::rev_parse::{
    resolve_revision, resolve_revision_for_range_end, split_double_dot_range,
    split_triple_dot_range,
};
use crate::state::resolve_head_for_repository;
use crate::worktree::worktree_rules::WorktreeRules;

/// What to compare when producing a structured file diff list.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffTarget {
    /// Working tree and index together vs `HEAD`'s tree (default uncommitted diff).
    WorktreeVsHead,
    /// Working tree (and index) vs a specific tree OID.
    WorktreeVsTree(ObjectId),
    /// Index vs `HEAD`'s tree (`--staged`).
    IndexVsHead,
    /// Working tree vs index (`--unstaged`).
    WorktreeVsIndex,
    /// Patch introduced by one commit (parent tree vs commit tree).
    Commit(ObjectId),
    /// Tree diff between two commits or trees (`old` may be absent for root commits).
    Trees {
        /// Older commit or tree (left side of the range).
        old: Option<ObjectId>,
        /// Newer commit or tree (right side).
        new: ObjectId,
    },
}

/// One changed file with structured hunks and metadata (returned by [`Diff::files`](crate::diff::Diff::files)).
///
/// Always carries [`Self::hunks`] when line diff was computed. For stat-or-patch listing rows
/// from [`Diff::files_for_entries`](crate::diff::Diff::files_for_entries), use [`ListedFileDiff`](crate::diff::ListedFileDiff)
/// instead (structured hunks and line counts are optional there).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde-models", derive(serde::Serialize))]
#[non_exhaustive]
pub struct FileDiff {
    /// Display path (new path, or old path for a deletion).
    pub path: String,
    /// Pre-rename path when it differs from [`Self::path`].
    pub old_path: Option<String>,
    /// Change kind for this path.
    pub status: DiffStatus,
    /// Old git mode (octal), when present on this side.
    pub old_mode: Option<String>,
    /// New git mode (octal), when present on this side.
    pub new_mode: Option<String>,
    /// Old blob OID on this side (zero when absent).
    pub old_oid: ObjectId,
    /// New blob OID on this side (zero when absent).
    pub new_oid: ObjectId,
    /// True when either side was treated as binary (NUL in the first 8 KiB).
    pub binary: bool,
    /// Old-side byte length (for binary `--stat` and JSON).
    pub old_size: u64,
    /// New-side byte length (for binary `--stat` and JSON).
    pub new_size: u64,
    /// True when blob content changed (not a mode-only touch on the same OID).
    pub content_changed: bool,
    /// Old side was decoded with lossy UTF-8.
    pub old_encoding_lossy: bool,
    /// New side was decoded with lossy UTF-8.
    pub new_encoding_lossy: bool,
    /// Structured line hunks for text files.
    pub hunks: Vec<StructuredHunk>,
    /// Precomputed line counts when stat was requested without building hunks.
    pub line_stat: Option<LineStat>,
}

/// Resolved diff mode and normalized pathspecs.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct DiffArguments {
    /// What to diff.
    pub target: DiffTarget,
    /// Path limit (entire tree when unscoped).
    pub pathspec: Pathspec,
}

/// Unparsed `grit diff` flags and operands, as the user typed them.
///
/// [`Diff::resolve_request`](crate::diff::Diff::resolve_request) turns this into a [`DiffArguments`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DiffRequest {
    /// Compare the index with `HEAD` (`--staged`).
    pub staged: bool,
    /// Compare the working tree with the index (`--unstaged`).
    pub unstaged: bool,
    /// Compare the working tree with this revision instead of `HEAD` (`--against`).
    pub against: Option<String>,
    /// Operands before `--`: revisions, ranges, or paths given without `--`.
    pub positionals: Vec<String>,
    /// Paths after `--`.
    pub paths: Vec<String>,
    /// Pathspecs read from a file (`--pathspec-from-file`), placed before the path operands.
    ///
    /// `Some` means a file was supplied, even when it held no entries: the combined pathspec
    /// list must then be non-empty.
    pub pathspec_file: Option<Vec<String>>,
}

impl DiffRequest {
    /// Sets [`staged`](Self::staged).
    #[must_use]
    pub const fn with_staged(mut self, staged: bool) -> Self {
        self.staged = staged;
        self
    }

    /// Sets [`unstaged`](Self::unstaged).
    #[must_use]
    pub const fn with_unstaged(mut self, unstaged: bool) -> Self {
        self.unstaged = unstaged;
        self
    }

    /// Sets [`against`](Self::against).
    #[must_use]
    pub fn with_against(mut self, against: Option<String>) -> Self {
        self.against = against;
        self
    }

    /// Sets [`positionals`](Self::positionals).
    #[must_use]
    pub fn with_positionals(mut self, positionals: Vec<String>) -> Self {
        self.positionals = positionals;
        self
    }

    /// Sets [`paths`](Self::paths).
    #[must_use]
    pub fn with_paths(mut self, paths: Vec<String>) -> Self {
        self.paths = paths;
        self
    }

    /// Sets [`pathspec_file`](Self::pathspec_file).
    #[must_use]
    pub fn with_pathspec_file(mut self, pathspec_file: Option<Vec<String>>) -> Self {
        self.pathspec_file = pathspec_file;
        self
    }
}

/// Invalid `grit diff` argument combinations or revision parsing failures.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum ResolveDiffArgumentsError {
    /// `--staged` and `--unstaged` together.
    #[error("--staged and --unstaged cannot be combined")]
    StagedAndUnstaged,

    /// `--staged` with commit arguments or `--against`.
    #[error("--staged cannot be combined with revision arguments or --against")]
    StagedWithRevisions,

    /// `--unstaged` with commit arguments or `--against`.
    #[error("--unstaged cannot be combined with revision arguments or --against")]
    UnstagedWithRevisions,

    /// More than two commit-ish positionals (excluding range syntax in one token).
    #[error("at most two commits, or one two-dot range such as A..B")]
    TooManyRevisions,

    /// `--against` with commit positionals.
    #[error("--against compares the worktree to a ref and takes no commit arguments")]
    AgainstWithCommits,

    /// Second positional after a range token should be passed after `--`.
    #[error(
        "a two-dot or three-dot range uses the other positional as a path limit; pass paths after `--`"
    )]
    RangeWithSecondRevision,

    /// A working-tree comparison, or path limits for one, in a repository without a work tree.
    #[error("grit diff needs a working tree")]
    NoWorkTree,

    /// A revision operand does not name an object.
    ///
    /// Resolution failures outside the revision area (a damaged object, an unreadable ref)
    /// are returned in their own area instead.
    #[error("could not resolve '{spec}'")]
    UnresolvedRevision {
        /// The operand as given.
        spec: String,
        /// Why resolution failed.
        #[source]
        source: Box<crate::error::RevisionError>,
    },

    /// A revision (after peeling tags) names a tree or blob instead of a commit.
    #[error("object {oid} does not name a commit")]
    NotACommit {
        /// The tree or blob the revision led to.
        oid: ObjectId,
    },

    /// A pathspec could not be parsed or normalized.
    #[error(transparent)]
    Pathspec(#[from] PathspecResolveError),
}

impl From<ResolveDiffArgumentsError> for Error {
    fn from(err: ResolveDiffArgumentsError) -> Self {
        Self::Diff(DiffError::Arguments(err))
    }
}

type ResolveResult<T> = Result<T>;

/// Decide what `grit diff` compares and which paths it is limited to.
///
/// Operands before `--` that are not revisions but name known paths (in the index, `HEAD`, or
/// the working tree) are treated as paths, so `grit diff file.txt` and `grit diff HEAD~1
/// file.txt` work without `--`. One operand selects a commit's own patch, or a tree diff for
/// `A..B` / `A...B` (merge base of `A` and `B` against `B`); two operands compare two commits.
/// With no operands the working tree is compared with `HEAD`, or with
/// [`DiffRequest::against`].
///
/// Working-tree pathspecs must match a known path; commit and range pathspecs only need to
/// parse, so paths deleted on either side can still be named.
/// An unresolved operand falls back to a working-tree path only when no path operands or
/// pathspec-file entries were supplied; otherwise its revision error is preserved.
///
/// # Parameters
///
/// - `repo` - repository the revisions and paths belong to.
/// - `cwd_prefix` - path from the work tree root to the process cwd (from
///   [`pathdiff`](crate::worktree::pathspec::pathdiff)); `None` at the root, when unknown, or in
///   a bare repository.
/// - `request` - flags and operands as given.
///
/// # Errors
///
/// - Flag conflicts: [`ResolveDiffArgumentsError::StagedAndUnstaged`],
///   [`StagedWithRevisions`](ResolveDiffArgumentsError::StagedWithRevisions),
///   [`UnstagedWithRevisions`](ResolveDiffArgumentsError::UnstagedWithRevisions),
///   [`TooManyRevisions`](ResolveDiffArgumentsError::TooManyRevisions),
///   [`AgainstWithCommits`](ResolveDiffArgumentsError::AgainstWithCommits),
///   [`RangeWithSecondRevision`](ResolveDiffArgumentsError::RangeWithSecondRevision).
/// - Revisions: [`UnresolvedRevision`](ResolveDiffArgumentsError::UnresolvedRevision),
///   [`NotACommit`](ResolveDiffArgumentsError::NotACommit),
///   [`RevisionError::NoMergeBase`](crate::error::RevisionError::NoMergeBase),
///   [`RevisionError::MultipleMergeBases`](crate::error::RevisionError::MultipleMergeBases).
/// - Working tree: [`NoWorkTree`](ResolveDiffArgumentsError::NoWorkTree) when the target reads
///   the working tree in a bare repository.
/// - Paths: [`Pathspec`](ResolveDiffArgumentsError::Pathspec), or
///   [`crate::worktree::WorktreeError::PathspecNoMatch`].
pub(crate) fn resolve_diff_request(
    repo: &Repository,
    cwd_prefix: Option<&str>,
    request: &DiffRequest,
) -> ResolveResult<DiffArguments> {
    let arguments = resolve_diff_request_in(repo, cwd_prefix, request)?;
    let reads_worktree = matches!(
        arguments.target,
        DiffTarget::WorktreeVsHead | DiffTarget::WorktreeVsTree(_) | DiffTarget::WorktreeVsIndex
    );
    if reads_worktree && repo.work_tree().is_none() {
        return Err(ResolveDiffArgumentsError::NoWorkTree.into());
    }
    Ok(arguments)
}

fn resolve_diff_request_in(
    repo: &Repository,
    cwd_prefix: Option<&str>,
    request: &DiffRequest,
) -> ResolveResult<DiffArguments> {
    let (commits, path_args) = disambiguate_diff_revision_and_paths(
        repo,
        cwd_prefix,
        request.positionals.clone(),
        request.paths.clone(),
    );
    let file_paths = request.pathspec_file.as_deref().unwrap_or_default();
    let path_tokens = [file_paths, path_args.as_slice()].concat();
    if (request.pathspec_file.is_some() || !request.paths.is_empty())
        && (path_tokens.is_empty() || path_tokens.iter().any(String::is_empty))
    {
        return Err(
            ResolveDiffArgumentsError::Pathspec(PathspecResolveError::EmptyPathspec).into(),
        );
    }
    let against = request.against.as_deref();

    if request.staged && request.unstaged {
        return Err(ResolveDiffArgumentsError::StagedAndUnstaged.into());
    }
    if request.staged || request.unstaged {
        if !commits.is_empty() || against.is_some() {
            return Err(if request.staged {
                crate::error::Error::from(ResolveDiffArgumentsError::StagedWithRevisions)
            } else {
                crate::error::Error::from(ResolveDiffArgumentsError::UnstagedWithRevisions)
            });
        }
        return Ok(DiffArguments {
            target: if request.staged {
                DiffTarget::IndexVsHead
            } else {
                DiffTarget::WorktreeVsIndex
            },
            pathspec: pathspec_from_resolved_specs(resolve_worktree_diff_pathspecs(
                repo,
                cwd_prefix,
                &path_tokens,
            )?),
        });
    }
    if commits.len() > 2 {
        return Err(ResolveDiffArgumentsError::TooManyRevisions.into());
    }
    if against.is_some() && !commits.is_empty() {
        return Err(ResolveDiffArgumentsError::AgainstWithCommits.into());
    }

    let trees = |old: ObjectId, new: ObjectId, pathspec: Pathspec| DiffArguments {
        target: DiffTarget::Trees {
            old: Some(old),
            new,
        },
        pathspec,
    };
    match commits.as_slice() {
        [] => {
            let pathspec = pathspec_from_resolved_specs(resolve_worktree_diff_pathspecs(
                repo,
                cwd_prefix,
                &path_tokens,
            )?);
            let target = match against {
                Some(spec) => DiffTarget::WorktreeVsTree(
                    repo.odb().commit_tree(&resolve_diff_commit(repo, spec)?)?,
                ),
                None => DiffTarget::WorktreeVsHead,
            };
            Ok(DiffArguments { target, pathspec })
        }
        [spec] => {
            if let Some((base, tip)) = parse_commit_range(repo, spec)? {
                let pathspec = resolve_commit_diff_pathspecs(repo, cwd_prefix, &path_tokens)?;
                return Ok(trees(base, tip, pathspec));
            }
            match resolve_diff_commit(repo, spec) {
                Ok(oid) => Ok(DiffArguments {
                    target: DiffTarget::Commit(oid),
                    pathspec: resolve_commit_diff_pathspecs(repo, cwd_prefix, &path_tokens)?,
                }),
                // Neither a revision nor (per disambiguation) a known path: report it as a path.
                Err(_) if path_tokens.is_empty() => Ok(DiffArguments {
                    target: DiffTarget::WorktreeVsIndex,
                    pathspec: pathspec_from_resolved_specs(resolve_worktree_diff_pathspecs(
                        repo,
                        cwd_prefix,
                        std::slice::from_ref(spec),
                    )?),
                }),
                Err(err) => Err(err),
            }
        }
        [first, second] => {
            if let Some((base, tip)) = parse_commit_range(repo, first)? {
                if !token_is_known_worktree_pathspec(repo, cwd_prefix, second) {
                    resolve_diff_commit(repo, second)?;
                    return Err(ResolveDiffArgumentsError::RangeWithSecondRevision.into());
                }
                let range_paths = [file_paths, std::slice::from_ref(second)].concat();
                let pathspec = resolve_commit_diff_pathspecs(repo, cwd_prefix, &range_paths)?;
                return Ok(trees(base, tip, pathspec));
            }
            let base = resolve_diff_commit(repo, first)?;
            let tip = resolve_diff_commit(repo, second)?;
            let pathspec = resolve_commit_diff_pathspecs(repo, cwd_prefix, &path_tokens)?;
            Ok(trees(base, tip, pathspec))
        }
        _ => Err(ResolveDiffArgumentsError::TooManyRevisions.into()),
    }
}

pub(crate) fn include_file_in_diff(file: &FileDiff, opts: &DiffOptions) -> bool {
    if !opts.whitespace.is_active() || file.binary {
        return true;
    }
    if matches!(
        file.status,
        DiffStatus::Renamed
            | DiffStatus::Added
            | DiffStatus::Deleted
            | DiffStatus::Copied
            | DiffStatus::TypeChanged
    ) {
        return true;
    }
    if file.old_mode != file.new_mode {
        return true;
    }
    !file.hunks.is_empty()
}

pub(crate) fn collect_files_for_target(
    repo: &Repository,
    target: &DiffTarget,
    pathspecs: &[String],
    opts: DiffOptions,
) -> Result<Vec<FileDiff>> {
    let config = repo.config().snapshot()?;
    let thread_policy = repo.thread_policy();
    // Git uses similarity 50 by default; when renames are off, skip detection (101 = never).
    let rename_threshold = opts.renames.threshold_percent().unwrap_or(101);

    let files = match target {
        DiffTarget::WorktreeVsHead => {
            let head_tree = resolve_head_for_repository(repo)?.tree(repo.odb())?;
            let changes = filter_file_changes(
                worktree_changes(repo, head_tree.as_ref(), rename_threshold, pathspecs)?,
                repo,
                pathspecs,
            )?;
            file_diffs_from_worktree_changes(repo, &changes, &config, &thread_policy, opts.clone())?
        }
        DiffTarget::WorktreeVsTree(tree) => {
            let changes = filter_file_changes(
                worktree_changes(repo, Some(tree), rename_threshold, pathspecs)?,
                repo,
                pathspecs,
            )?;
            file_diffs_from_worktree_changes(repo, &changes, &config, &thread_policy, opts.clone())?
        }
        DiffTarget::IndexVsHead => {
            let index = repo.load_index()?;
            let head_tree = resolve_head_for_repository(repo)?.tree(repo.odb())?;
            let restrict =
                pathspec_restrict_paths_for_scan(repo, &index, pathspecs, head_tree.as_ref())?;
            let changes = filter_file_changes(
                staged_changes(repo, rename_threshold, restrict)?,
                repo,
                pathspecs,
            )?;
            file_diffs_from_worktree_changes(repo, &changes, &config, &thread_policy, opts.clone())?
        }
        DiffTarget::WorktreeVsIndex => {
            let changes = filter_file_changes(
                unstaged_changes(repo, rename_threshold, pathspecs)?,
                repo,
                pathspecs,
            )?;
            file_diffs_from_worktree_changes(repo, &changes, &config, &thread_policy, opts.clone())?
        }
        DiffTarget::Commit(oid) => {
            let items = commit_changes(
                repo,
                oid,
                pathspecs,
                &config,
                &thread_policy,
                opts.clone(),
                rename_threshold,
            )?;
            filter_and_map_tree_structured(items, repo, pathspecs, opts)?
        }
        DiffTarget::Trees { old, new } => {
            let items = if let Some(base) = old {
                tree_commit_changes(
                    repo,
                    base,
                    new,
                    pathspecs,
                    &config,
                    &thread_policy,
                    opts.clone(),
                    rename_threshold,
                )?
            } else {
                empty_tree_to_side_changes(
                    repo,
                    new,
                    pathspecs,
                    &config,
                    &thread_policy,
                    opts.clone(),
                    rename_threshold,
                )?
            };
            filter_and_map_tree_structured(items, repo, pathspecs, opts)?
        }
    };
    Ok(files)
}

/// Metadata entries for a target that compares stored objects ([`DiffTarget::Commit`] and
/// [`DiffTarget::Trees`]), sorted by path; `None` for a target that reads the index or working
/// tree.
pub(crate) fn stored_target_entries(
    repo: &Repository,
    target: &DiffTarget,
    pathspecs: &[String],
    options: &DiffOptions,
) -> Result<Option<super::core::DiffEntriesResult>> {
    let rename_threshold = options.rename_threshold_u32();
    let entries = match target {
        DiffTarget::Commit(oid) => {
            let config = repo.config().snapshot()?;
            commit_diff_entries(
                repo,
                oid,
                pathspecs,
                &config,
                &repo.thread_policy(),
                rename_threshold,
            )?
        }
        DiffTarget::Trees { old, new } => {
            let config = repo.config().snapshot()?;
            let thread_policy = repo.thread_policy();
            match old {
                Some(base) => tree_commit_diff_entries(
                    repo,
                    base,
                    new,
                    pathspecs,
                    &config,
                    &thread_policy,
                    rename_threshold,
                )?,
                None => empty_tree_to_side_diff_entries(
                    repo,
                    new,
                    pathspecs,
                    &config,
                    &thread_policy,
                    rename_threshold,
                )?,
            }
        }
        DiffTarget::WorktreeVsHead
        | DiffTarget::WorktreeVsTree(_)
        | DiffTarget::IndexVsHead
        | DiffTarget::WorktreeVsIndex => return Ok(None),
    };
    Ok(Some(entries))
}

/// Keep the entries within `pathspecs` whose status passes `options.filter` (`--diff-filter`).
pub(crate) fn limit_target_entries(
    repo: &Repository,
    mut result: super::core::DiffEntriesResult,
    pathspecs: &[String],
    options: &DiffOptions,
) -> Result<super::core::DiffEntriesResult> {
    let entries = if pathspecs.is_empty() {
        result.entries
    } else {
        let matcher = repo.pathspec_matcher(pathspecs)?;
        result
            .entries
            .into_iter()
            .filter(|entry| diff_entry_matches(&matcher, entry))
            .collect()
    };
    result.entries = apply_diff_filter(entries, options.filter);
    Ok(result)
}

fn filter_and_map_tree_structured(
    items: Vec<TreeDiffStructured>,
    repo: &Repository,
    pathspecs: &[String],
    opts: DiffOptions,
) -> Result<Vec<FileDiff>> {
    let config = repo.config().snapshot()?;
    let funcname_attrs = PatchFuncnameAttrs::load_for_diff(repo)?;
    Ok(filter_tree_diff(items, repo, pathspecs)?
        .into_iter()
        .map(|t| file_diff_from_tree_structured(repo, config.as_ref(), &funcname_attrs, t))
        .filter(|f| include_file_in_diff(f, &opts))
        .collect())
}

pub(crate) fn file_diff_from_tree_structured(
    repo: &Repository,
    config: &ConfigSet,
    funcname_attrs: &PatchFuncnameAttrs,
    t: TreeDiffStructured,
) -> FileDiff {
    let e = &t.entry;
    let path = e
        .new_path
        .clone()
        .or_else(|| e.old_path.clone())
        .unwrap_or_default();
    let old_path = e.old_path.clone().filter(|op| *op != path);
    let mut structured = t.structured;
    if !t.binary && !structured.hunks.is_empty() {
        if let Ok(Some(matcher)) = funcname_attrs.matcher_arc_for_path(repo, config, &path) {
            if let (Ok((old_bytes, _)), Ok((new_bytes, _))) = (
                super::tree_content::load_old_side(repo.odb(), e, None, None),
                super::tree_content::load_new_side(repo.odb(), e, None, None),
            ) {
                let (old_text, _) =
                    crate::diff::structured::side_texts_for_diff(&old_bytes, &new_bytes);
                crate::diff::structured::apply_patch_funcname_to_hunks(
                    &mut structured.hunks,
                    &old_text,
                    Some(&matcher),
                );
            }
        }
    }
    FileDiff {
        path,
        old_path,
        status: e.status,
        old_mode: structured.old_mode,
        new_mode: structured.new_mode,
        old_oid: e.old_oid,
        new_oid: e.new_oid,
        binary: t.binary,
        old_size: t.old_size,
        new_size: t.new_size,
        content_changed: e.old_oid != e.new_oid,
        old_encoding_lossy: structured.old_encoding_lossy,
        new_encoding_lossy: structured.new_encoding_lossy,
        hunks: structured.hunks,
        line_stat: None,
    }
}

/// Patch-style [`FileDiff`] rows from loaded work-tree or index [`FileChange`] values.
///
/// Applies `.gitattributes` `diff` drivers to each hunk's `context`, matching `git diff`.
///
/// # Errors
///
/// Propagates config and attribute load failures.
pub(crate) fn file_diffs_from_changes(
    repo: &Repository,
    changes: &[FileChange],
    opts: DiffOptions,
) -> Result<Vec<FileDiff>> {
    let config = repo.config().snapshot()?;
    let thread_policy = repo.thread_policy();
    file_diffs_from_worktree_changes(repo, changes, &config, &thread_policy, opts)
}

/// Patch-style [`FileDiff`] rows from tree diff entries.
///
/// Applies `.gitattributes` `diff` drivers to each hunk's `context`, matching `git diff`.
///
/// # Errors
///
/// Propagates object database and attribute load failures.
pub(crate) fn file_diffs_from_entries(
    repo: &Repository,
    entries: Vec<DiffEntry>,
    opts: DiffOptions,
) -> Result<Vec<FileDiff>> {
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let config = repo.config().snapshot()?;
    let thread_policy = repo.thread_policy();
    let opts = opts.cap_word_level_inline_for_changed_files(entries.len());
    let path_attrs = super::path_attrs::DiffPathAttrs::load(repo)?;
    let structured = tree_diff_structured_parallel(
        repo.odb(),
        entries,
        config.as_ref(),
        &thread_policy,
        opts.clone(),
        Some(path_attrs),
    )?;
    let funcname_attrs = PatchFuncnameAttrs::load_for_diff(repo)?;
    Ok(structured
        .into_iter()
        .map(|t| file_diff_from_tree_structured(repo, config.as_ref(), &funcname_attrs, t))
        .filter(|f| include_file_in_diff(f, &opts))
        .collect())
}

fn file_diffs_from_worktree_changes(
    repo: &Repository,
    changes: &[FileChange],
    config: &ConfigSet,
    thread_policy: &ThreadPolicy,
    opts: DiffOptions,
) -> Result<Vec<FileDiff>> {
    let opts = opts.cap_word_level_inline_for_changed_files(changes.len());
    let funcname_attrs = PatchFuncnameAttrs::load_for_diff(repo)?;
    let mut par_opts = thread_policy.resolve(ParallelOp::DiffContent, config);
    par_opts.min_items = 0;
    let est_bytes = changes.len().saturating_mul(8192);
    Ok(par_map(changes, par_opts, est_bytes, |fc| {
        build_file_diff(repo, config, &funcname_attrs, fc, opts.clone())
    })
    .into_iter()
    .filter(|f| include_file_in_diff(f, &opts))
    .collect())
}

fn build_file_diff(
    repo: &Repository,
    config: &ConfigSet,
    funcname_attrs: &PatchFuncnameAttrs,
    fc: &FileChange,
    diff_options: DiffOptions,
) -> FileDiff {
    let mut structured = fc.structured(diff_options.clone());
    if !fc.binary && !structured.hunks.is_empty() {
        if let Ok(Some(matcher)) = funcname_attrs.matcher_arc_for_path(repo, config, &fc.path) {
            let (old_text, _) =
                crate::diff::structured::side_texts_for_diff(&fc.old_bytes, &fc.new_bytes);
            crate::diff::structured::apply_patch_funcname_to_hunks(
                &mut structured.hunks,
                &old_text,
                Some(&matcher),
            );
        }
    }
    FileDiff {
        path: fc.path.clone(),
        old_path: fc.old_path.clone(),
        status: fc.status,
        old_mode: structured.old_mode,
        new_mode: structured.new_mode,
        old_oid: fc.old_oid,
        new_oid: fc.new_oid,
        binary: fc.binary,
        old_size: fc.old_bytes.byte_len(),
        new_size: fc.new_bytes.byte_len(),
        content_changed: fc.content_changed,
        old_encoding_lossy: structured.old_encoding_lossy,
        new_encoding_lossy: structured.new_encoding_lossy,
        hunks: structured.hunks,
        line_stat: None,
    }
}

fn token_is_diff_revision(repo: &Repository, token: &str) -> bool {
    resolve_diff_commit(repo, token).is_ok()
        || parse_commit_range(repo, token).ok().flatten().is_some()
}

fn token_is_known_worktree_pathspec(
    repo: &Repository,
    cwd_prefix: Option<&str>,
    token: &str,
) -> bool {
    let Ok(resolved) = repo.resolve_worktree_pathspec(token, cwd_prefix) else {
        return false;
    };
    pathspec_matches_known_in_repository(repo, &resolved).unwrap_or(false)
}

/// Move operands that clap placed before `--` but that name paths rather than revisions.
fn disambiguate_diff_revision_and_paths(
    repo: &Repository,
    cwd_prefix: Option<&str>,
    mut commits: Vec<String>,
    mut paths: Vec<String>,
) -> (Vec<String>, Vec<String>) {
    if !paths.is_empty() {
        return (commits, paths);
    }
    let is_path = |token: &str| token_is_known_worktree_pathspec(repo, cwd_prefix, token);
    match commits.as_slice() {
        [first, second]
            if token_is_diff_revision(repo, first)
                && !token_is_diff_revision(repo, second)
                && is_path(second) =>
        {
            paths.extend(commits.pop());
        }
        [only] if !token_is_diff_revision(repo, only) && is_path(only) => {
            paths.extend(commits.pop());
        }
        _ => {}
    }
    if paths.is_empty() {
        while let [_, .., tail] = commits.as_slice() {
            if token_is_diff_revision(repo, tail) || !is_path(tail) {
                break;
            }
            paths.extend(commits.pop());
        }
    }
    (commits, paths)
}

fn pathspec_resolution_root(repo: &Repository) -> &Path {
    repo.work_tree().unwrap_or_else(|| repo.git_dir())
}

/// Working-tree diffs: every pathspec must match a path in the index, `HEAD`, or on disk.
fn resolve_worktree_diff_pathspecs(
    repo: &Repository,
    cwd_prefix: Option<&str>,
    raw_paths: &[String],
) -> ResolveResult<Vec<String>> {
    if raw_paths.is_empty() {
        return Ok(Vec::new());
    }
    if repo.work_tree().is_none() {
        return Err(ResolveDiffArgumentsError::NoWorkTree.into());
    }
    raw_paths
        .iter()
        .map(|pathspec| {
            let resolved = repo
                .resolve_worktree_pathspec(pathspec, cwd_prefix)
                .map_err(ResolveDiffArgumentsError::Pathspec)?;
            ensure_pathspec_matches_known_in_repository(repo, pathspec, &resolved)?;
            Ok(resolved)
        })
        .collect()
}

/// Build a [`Pathspec`] from resolved work-tree-relative strings (empty → entire tree).
fn pathspec_from_resolved_specs(specs: Vec<String>) -> Pathspec {
    if specs.is_empty() {
        Pathspec::entire_tree(PathspecGlobalFlags::default())
    } else {
        Pathspec::scoped(specs, PathspecGlobalFlags::default())
    }
}

/// Normalize pathspecs for a commit or range diff to repository-relative form.
///
/// Unlike working-tree diffs, the paths need not exist in the current checkout (a path deleted
/// on the tip, or exclude magic, is fine), and a bare repository resolves them against the git
/// directory.
///
/// # Parameters
///
/// - `repo` - repository the paths belong to.
/// - `cwd_prefix` - path from the work tree root to the process cwd; `None` at the root, when
///   unknown, or in a bare repository.
/// - `raw_paths` - pathspecs as given.
///
/// # Errors
///
/// Returns [`ResolveDiffArgumentsError::Pathspec`] when a pathspec cannot be parsed or lies
/// outside the work tree.
pub(crate) fn resolve_commit_diff_pathspecs(
    repo: &Repository,
    cwd_prefix: Option<&str>,
    raw_paths: &[String],
) -> ResolveResult<Pathspec> {
    let specs: Vec<String> = if repo.work_tree().is_none() {
        let root = pathspec_resolution_root(repo);
        raw_paths
            .iter()
            .map(|pathspec| resolve_pathspec(pathspec, root, cwd_prefix))
            .collect()
    } else {
        raw_paths
            .iter()
            .map(|pathspec| {
                Ok(repo
                    .resolve_worktree_pathspec(pathspec, cwd_prefix)
                    .map_err(ResolveDiffArgumentsError::Pathspec)?)
            })
            .collect::<ResolveResult<Vec<_>>>()?
    };
    Ok(pathspec_from_resolved_specs(specs))
}

fn filter_file_changes(
    changes: Vec<FileChange>,
    repo: &Repository,
    specs: &[String],
) -> Result<Vec<FileChange>> {
    if specs.is_empty() {
        return Ok(changes);
    }
    let matcher = repo.pathspec_matcher(specs)?;
    Ok(changes
        .into_iter()
        .filter(|c| matcher.matches_change(&c.path, c.old_path.as_deref()))
        .collect())
}

fn diff_entry_matches(matcher: &PathspecMatcher<'_>, entry: &DiffEntry) -> bool {
    let path = entry
        .new_path
        .as_deref()
        .or(entry.old_path.as_deref())
        .unwrap_or("");
    matcher.matches_change(path, entry.old_path.as_deref())
}

fn filter_tree_diff(
    items: Vec<TreeDiffStructured>,
    repo: &Repository,
    specs: &[String],
) -> Result<Vec<TreeDiffStructured>> {
    if specs.is_empty() {
        return Ok(items);
    }
    let matcher = repo.pathspec_matcher(specs)?;
    Ok(items
        .into_iter()
        .filter(|item| diff_entry_matches(&matcher, &item.entry))
        .collect())
}

fn unstaged_changes(
    repo: &Repository,
    rename_threshold: u32,
    pathspecs: &[String],
) -> Result<Vec<FileChange>> {
    let mut index = repo.load_index()?;
    let restrict = pathspec_restrict_paths_for_scan(repo, &index, pathspecs, None)?;
    unstaged_changes_inner(repo, &mut index, rename_threshold, restrict)
}

fn unstaged_changes_inner(
    repo: &Repository,
    index: &mut Index,
    rename_threshold: u32,
    restrict_to_paths: Option<Arc<BTreeSet<String>>>,
) -> Result<Vec<FileChange>> {
    let work_tree = repo.work_tree().ok_or(RepositoryError::RequiresWorkTree)?;
    let rules = Arc::new(Mutex::new(WorktreeRules::from_repository(repo, index)?));
    let entries = unstaged_entries_in(
        repo,
        index,
        work_tree,
        &rules,
        rename_threshold,
        restrict_to_paths,
    )?;
    let side = WorktreeSide {
        work_tree,
        index,
        rules: &rules,
    };
    let path_attrs = super::path_attrs::DiffPathAttrs::load(repo)?;
    let config = repo.config().snapshot()?;
    load_changes(
        repo.odb(),
        entries,
        Some(&side),
        Some(path_attrs.as_ref()),
        Some(config.as_ref()),
    )
}

pub(super) fn diff_index_to_tree_for_paths(
    repo: &Repository,
    index: &Index,
    head_tree: Option<&ObjectId>,
    paths: &BTreeSet<String>,
) -> Result<Vec<DiffEntry>> {
    let odb = repo.odb();
    let mut result = Vec::new();
    for path in paths {
        let index_entry = index.get(path.as_bytes(), 0);
        if index_entry.is_some_and(|e| e.intent_to_add()) {
            continue;
        }
        let tree_side = match head_tree {
            Some(t) => odb
                .tree_entry_at_path(t, path.as_bytes())?
                .map(|e| (e.oid, e.mode)),
            None => None,
        };
        let (idx_oid, idx_mode) = index_entry
            .map(|e| (e.oid, e.mode))
            .unwrap_or((ObjectId::zero(), FileMode::ABSENT));
        let (tree_oid, tree_mode) = tree_side.unwrap_or((ObjectId::zero(), FileMode::new(0)));
        if index_entry.is_none() && tree_side.is_none() {
            continue;
        }
        if index_entry.is_some() && tree_side.is_none() {
            result.push(DiffEntry {
                status: DiffStatus::Added,
                old_path: None,
                new_path: Some(path.clone()),
                old_mode: FileMode::ABSENT,
                new_mode: idx_mode,
                old_oid: ObjectId::zero(),
                new_oid: idx_oid,
                score: None,
            });
            continue;
        }
        if index_entry.is_none() {
            result.push(DiffEntry {
                status: DiffStatus::Deleted,
                old_path: Some(path.clone()),
                new_path: None,
                old_mode: tree_mode,
                new_mode: FileMode::ABSENT,
                old_oid: tree_oid,
                new_oid: ObjectId::zero(),
                score: None,
            });
            continue;
        }
        if idx_oid != tree_oid || idx_mode != tree_mode {
            result.push(DiffEntry {
                status: DiffStatus::for_content_change(tree_mode, idx_mode),
                old_path: Some(path.clone()),
                new_path: Some(path.clone()),
                old_mode: tree_mode,
                new_mode: idx_mode,
                old_oid: tree_oid,
                new_oid: idx_oid,
                score: None,
            });
        }
    }
    Ok(result)
}

fn staged_changes(
    repo: &Repository,
    rename_threshold: u32,
    restrict_to_paths: Option<Arc<BTreeSet<String>>>,
) -> Result<Vec<FileChange>> {
    let index = repo.load_index()?;
    let entries = staged_entries_in(repo, &index, rename_threshold, restrict_to_paths.as_deref())?;
    load_object_changes(repo, &entries)
}

fn worktree_changes(
    repo: &Repository,
    base_tree: Option<&ObjectId>,
    rename_threshold: u32,
    pathspecs: &[String],
) -> Result<Vec<FileChange>> {
    let work_tree = repo.work_tree().ok_or(RepositoryError::RequiresWorkTree)?;
    let mut index = repo.load_index()?;
    let restrict = pathspec_restrict_paths_for_scan(repo, &index, pathspecs, base_tree)?;
    let rules = Arc::new(Mutex::new(WorktreeRules::from_repository(repo, &index)?));
    let entries = worktree_entries_in(
        repo,
        &mut index,
        work_tree,
        &rules,
        base_tree,
        rename_threshold,
        restrict,
    )?;
    let side = WorktreeSide {
        work_tree,
        index: &index,
        rules: &rules,
    };
    let path_attrs = super::path_attrs::DiffPathAttrs::load(repo)?;
    let config = repo.config().snapshot()?;
    load_changes(
        repo.odb(),
        entries,
        Some(&side),
        Some(path_attrs.as_ref()),
        Some(config.as_ref()),
    )
}

fn pathspec_matcher_for_stored_diff<'a>(
    repo: &'a Repository,
    pathspecs: &'a [String],
) -> Result<Option<crate::pathspec::PathspecMatcher<'a>>> {
    if pathspecs.is_empty() {
        Ok(None)
    } else {
        Ok(Some(repo.pathspec_matcher(pathspecs)?))
    }
}

fn tree_commit_diff_entries(
    repo: &Repository,
    base: &ObjectId,
    tip: &ObjectId,
    pathspecs: &[String],
    config: &ConfigSet,
    thread_policy: &ThreadPolicy,
    rename_threshold: u32,
) -> Result<super::core::DiffEntriesResult> {
    let odb = repo.odb();
    let base_tree = super::core::tree_oid_for_diff_side(odb, base)?;
    let tip_tree = super::core::tree_oid_for_diff_side(odb, tip)?;
    let pathspec_matcher = pathspec_matcher_for_stored_diff(repo, pathspecs)?;
    let mut result = super::core::diff_trees_with_renames_for_pathspecs_and_policy_result(
        odb,
        Some(&base_tree),
        Some(&tip_tree),
        "",
        pathspecs,
        pathspec_matcher.as_ref(),
        rename_threshold,
        config,
        thread_policy,
    )?;
    sort_entries_by_path(&mut result.entries);
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
fn tree_commit_changes(
    repo: &Repository,
    base: &ObjectId,
    tip: &ObjectId,
    pathspecs: &[String],
    config: &ConfigSet,
    thread_policy: &ThreadPolicy,
    diff_options: DiffOptions,
    rename_threshold: u32,
) -> Result<Vec<TreeDiffStructured>> {
    let result = tree_commit_diff_entries(
        repo,
        base,
        tip,
        pathspecs,
        config,
        thread_policy,
        rename_threshold,
    )?;
    let path_attrs = super::path_attrs::DiffPathAttrs::load(repo)?;
    tree_diff_structured_parallel(
        repo.odb(),
        result.entries,
        config,
        thread_policy,
        diff_options,
        Some(path_attrs),
    )
}

fn commit_diff_entries(
    repo: &Repository,
    oid: &ObjectId,
    pathspecs: &[String],
    config: &ConfigSet,
    thread_policy: &ThreadPolicy,
    rename_threshold: u32,
) -> Result<super::core::DiffEntriesResult> {
    let commit = repo.read_commit_with_replace(oid)?;
    let new_tree = commit.tree;
    let parent_ctx = crate::shallow::EffectiveCommitParents::load(repo);
    let effective_parents = parent_ctx.for_commit(*oid, &commit.parents);
    let old_tree = match effective_parents.first() {
        Some(parent) => Some(repo.read_commit_with_replace(parent)?.tree),
        None => None,
    };

    let pathspec_matcher = pathspec_matcher_for_stored_diff(repo, pathspecs)?;
    let mut result = super::core::diff_trees_with_renames_for_pathspecs_and_policy_result(
        repo.odb(),
        old_tree.as_ref(),
        Some(&new_tree),
        "",
        pathspecs,
        pathspec_matcher.as_ref(),
        rename_threshold,
        config,
        thread_policy,
    )?;
    sort_entries_by_path(&mut result.entries);
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
fn commit_changes(
    repo: &Repository,
    oid: &ObjectId,
    pathspecs: &[String],
    config: &ConfigSet,
    thread_policy: &ThreadPolicy,
    diff_options: DiffOptions,
    rename_threshold: u32,
) -> Result<Vec<TreeDiffStructured>> {
    let result = commit_diff_entries(
        repo,
        oid,
        pathspecs,
        config,
        thread_policy,
        rename_threshold,
    )?;
    let path_attrs = super::path_attrs::DiffPathAttrs::load(repo)?;
    tree_diff_structured_parallel(
        repo.odb(),
        result.entries,
        config,
        thread_policy,
        diff_options,
        Some(path_attrs),
    )
}

fn empty_tree_to_side_diff_entries(
    repo: &Repository,
    side: &ObjectId,
    pathspecs: &[String],
    config: &ConfigSet,
    thread_policy: &ThreadPolicy,
    rename_threshold: u32,
) -> Result<super::core::DiffEntriesResult> {
    let tip_tree = super::core::tree_oid_for_diff_side(repo.odb(), side)?;
    let pathspec_matcher = pathspec_matcher_for_stored_diff(repo, pathspecs)?;
    let mut result = super::core::diff_trees_with_renames_for_pathspecs_and_policy_result(
        repo.odb(),
        None,
        Some(&tip_tree),
        "",
        pathspecs,
        pathspec_matcher.as_ref(),
        rename_threshold,
        config,
        thread_policy,
    )?;
    sort_entries_by_path(&mut result.entries);
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
fn empty_tree_to_side_changes(
    repo: &Repository,
    side: &ObjectId,
    pathspecs: &[String],
    config: &ConfigSet,
    thread_policy: &ThreadPolicy,
    diff_options: DiffOptions,
    rename_threshold: u32,
) -> Result<Vec<TreeDiffStructured>> {
    let result = empty_tree_to_side_diff_entries(
        repo,
        side,
        pathspecs,
        config,
        thread_policy,
        rename_threshold,
    )?;
    let path_attrs = super::path_attrs::DiffPathAttrs::load(repo)?;
    tree_diff_structured_parallel(
        repo.odb(),
        result.entries,
        config,
        thread_policy,
        diff_options,
        Some(path_attrs),
    )
}

fn peel_diff_commit(repo: &Repository, oid: ObjectId) -> ResolveResult<ObjectId> {
    Ok(peel_tags_to_commit(repo, oid)?
        .map_err(|oid| ResolveDiffArgumentsError::NotACommit { oid })?)
}

/// Resolve a revision operand to a commit, peeling annotated tags.
fn resolve_diff_commit(repo: &Repository, spec: &str) -> ResolveResult<ObjectId> {
    let oid = resolve_revision(repo, spec).map_err(|err| match err {
        crate::error::Error::Revision(source) => ResolveDiffArgumentsError::UnresolvedRevision {
            spec: spec.to_owned(),
            source: Box::new(source),
        }
        .into(),
        other => other,
    })?;
    peel_diff_commit(repo, oid)
}

/// Resolve one side of `A..B` / `A...B`; an empty side means `HEAD`.
fn resolve_diff_range_end(repo: &Repository, spec: &str) -> ResolveResult<ObjectId> {
    let spec = if spec.is_empty() { "HEAD" } else { spec };
    peel_diff_commit(repo, resolve_revision_for_range_end(repo, spec)?)
}

/// `(old, new)` commits for a two-dot or three-dot range, or `None` when `spec` is not a range.
fn parse_commit_range(
    repo: &Repository,
    spec: &str,
) -> ResolveResult<Option<(ObjectId, ObjectId)>> {
    if let Some((left, right)) = split_triple_dot_range(spec) {
        let left = resolve_diff_range_end(repo, left)?;
        let right = resolve_diff_range_end(repo, right)?;
        let base = merge_base_for_diff_two_commits(repo, left, right)?;
        return Ok(Some((base, right)));
    }
    let Some((left, right)) = split_double_dot_range(spec) else {
        return Ok(None);
    };
    Ok(Some((
        resolve_diff_range_end(repo, left)?,
        resolve_diff_range_end(repo, right)?,
    )))
}

/// Unstaged file diffs with staged peer hunks per path (for stable hunk ids).
pub(crate) type UnstagedDiffWithPeers = (
    Vec<FileDiff>,
    std::collections::HashMap<String, Vec<StructuredHunk>>,
);

pub(crate) type UnstagedRawWithPeers = (
    Vec<FileChange>,
    std::collections::HashMap<String, Vec<StructuredHunk>>,
);

/// Raw unstaged [`FileChange`] rows plus staged peer hunks (no structured diff built yet).
pub(crate) fn unstaged_raw_changes_with_peer_hunks(
    repo: &Repository,
    pathspecs: &[String],
    opts: DiffOptions,
) -> Result<UnstagedRawWithPeers> {
    let mut index = repo.load_index()?;
    unstaged_raw_changes_with_peer_hunks_in(repo, &mut index, pathspecs, opts)
}

/// Like [`unstaged_raw_changes_with_peer_hunks`], diffing against the caller's already loaded
/// `index` (which stays the repository's on-disk index; the diff may update in-memory stat
/// bookkeeping on it).
pub(crate) fn unstaged_raw_changes_with_peer_hunks_in(
    repo: &Repository,
    index: &mut Index,
    pathspecs: &[String],
    opts: DiffOptions,
) -> Result<UnstagedRawWithPeers> {
    let rename_threshold = opts.renames.threshold_percent().unwrap_or(101);
    let literal_paths = exact_literal_pathspec_set(pathspecs, PathspecMatchContext::default());
    let head_tree = match literal_paths {
        Some(_) => resolve_head_for_repository(repo)?.tree(repo.odb())?,
        None => None,
    };
    let peer_hunks = staged_peer_hunks_for_pathspecs(
        repo,
        index,
        head_tree,
        literal_paths.as_ref(),
        pathspecs,
        opts.clone(),
        rename_threshold,
    )?;
    let restrict = literal_paths.filter(|paths| {
        paths
            .iter()
            .all(|p| path_is_exact_tracked_file(repo, index, head_tree, p).unwrap_or(false))
    });
    let unstaged = if let Some(paths) = restrict {
        unstaged_changes_inner(repo, index, rename_threshold, Some(Arc::new(paths)))?
    } else {
        filter_file_changes(
            unstaged_changes_inner(repo, index, rename_threshold, None)?,
            repo,
            pathspecs,
        )?
    };
    Ok((unstaged, peer_hunks))
}

fn path_has_staged_delta_vs_head_with_index(
    repo: &Repository,
    index: &Index,
    head_tree: Option<ObjectId>,
    path: &str,
) -> Result<bool> {
    let path_bytes = path.as_bytes();
    if index.get(path_bytes, 2).is_some() || index.get(path_bytes, 3).is_some() {
        return Ok(true);
    }
    let head_blob = match head_tree {
        Some(tree) => repo
            .odb()
            .tree_entry_at_path(&tree, path_bytes)?
            .map(|e| e.oid),
        None => None,
    };
    let Some(idx_entry) = index.get(path_bytes, 0) else {
        return Ok(head_blob.is_some());
    };
    match head_blob {
        None => Ok(true),
        Some(h) => Ok(idx_entry.oid != h),
    }
}

fn path_is_exact_tracked_file(
    repo: &Repository,
    index: &Index,
    head_tree: Option<ObjectId>,
    path: &str,
) -> Result<bool> {
    let path_bytes = path.as_bytes();
    if let Some(entry) = index.get(path_bytes, 0) {
        return Ok(entry.mode != FileMode::TREE);
    }
    match head_tree {
        Some(tree) => Ok(repo.odb().tree_entry_at_path(&tree, path_bytes)?.is_some()),
        None => Ok(false),
    }
}

/// Staged hunks per path for peer-aware hunk ids. `head_tree` must be `HEAD`'s tree whenever
/// `literal_paths` is set (it is only consulted then).
fn staged_peer_hunks_for_pathspecs(
    repo: &Repository,
    index: &Index,
    head_tree: Option<ObjectId>,
    literal_paths: Option<&BTreeSet<String>>,
    pathspecs: &[String],
    opts: DiffOptions,
    rename_threshold: u32,
) -> Result<std::collections::HashMap<String, Vec<StructuredHunk>>> {
    if let Some(literal_paths) = literal_paths {
        let all_exact_files = literal_paths
            .iter()
            .all(|p| path_is_exact_tracked_file(repo, index, head_tree, p).unwrap_or(false));
        if all_exact_files
            && literal_paths.iter().all(|p| {
                path_has_staged_delta_vs_head_with_index(repo, index, head_tree, p)
                    .map(|delta| !delta)
                    .unwrap_or(false)
            })
        {
            return Ok(std::collections::HashMap::new());
        }
    }
    let staged = filter_file_changes(
        staged_changes(repo, rename_threshold, None)?,
        repo,
        pathspecs,
    )?;
    Ok(staged
        .iter()
        .map(|fc| {
            let structured = fc.structured(opts.clone());
            (fc.path.clone(), structured.hunks)
        })
        .collect())
}

/// Unstaged [`FileDiff`] rows plus staged hunks on the same path (for stable hunk ids).
pub(crate) fn unstaged_file_diffs_with_peer_hunks(
    repo: &Repository,
    pathspecs: &[String],
    opts: DiffOptions,
) -> Result<UnstagedDiffWithPeers> {
    let config = repo.config().snapshot()?;
    let thread_policy = repo.thread_policy();
    let rename_threshold = opts.renames.threshold_percent().unwrap_or(101);
    let staged = filter_file_changes(
        staged_changes(repo, rename_threshold, None)?,
        repo,
        pathspecs,
    )?;
    let peer_hunks: std::collections::HashMap<String, Vec<StructuredHunk>> = staged
        .iter()
        .map(|fc| {
            let structured = fc.structured(opts.clone());
            (fc.path.clone(), structured.hunks)
        })
        .collect();
    let unstaged = filter_file_changes(
        unstaged_changes(repo, rename_threshold, pathspecs)?,
        repo,
        pathspecs,
    )?;
    let files = file_diffs_from_worktree_changes(repo, &unstaged, &config, &thread_policy, opts)?;
    Ok((files, peer_hunks))
}

/// Staged and unstaged file diffs for hunk id assignment (one staged scan per call).
#[non_exhaustive]
pub struct HunkDiffBundle {
    /// Unstaged side file rows.
    pub unstaged: Vec<FileDiff>,
    /// Staged hunks on the same path (for peer-aware ids).
    pub peer_hunks: std::collections::HashMap<String, Vec<StructuredHunk>>,
}

/// Load unstaged diffs and the staged peer hunks on the same paths.
///
/// Literal file pathspecs only scan those paths (and skip the staged side when it matches
/// `HEAD`); any other pathspec scans the whole index and filters.
///
/// # Errors
///
/// Propagates index, object database, and working tree read errors.
pub(crate) fn hunk_diff_bundle(
    repo: &Repository,
    pathspec: &Pathspec,
    opts: DiffOptions,
) -> Result<HunkDiffBundle> {
    let config = repo.config().snapshot()?;
    let thread_policy = repo.thread_policy();
    let (unstaged_fc, peer_hunks) =
        unstaged_raw_changes_with_peer_hunks(repo, pathspec.specs(), opts.clone())?;
    let unstaged =
        file_diffs_from_worktree_changes(repo, &unstaged_fc, &config, &thread_policy, opts)?;
    Ok(HunkDiffBundle {
        unstaged,
        peer_hunks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn include_file_omits_whitespace_only_modified() {
        let file = FileDiff {
            path: "x.txt".into(),
            old_path: None,
            status: DiffStatus::Modified,
            old_mode: Some("100644".into()),
            new_mode: Some("100644".into()),
            old_oid: ObjectId::from_hex("0000000000000000000000000000000000000001").unwrap(),
            new_oid: ObjectId::from_hex("0000000000000000000000000000000000000002").unwrap(),
            binary: false,
            old_size: 0,
            new_size: 0,
            content_changed: true,
            old_encoding_lossy: false,
            new_encoding_lossy: false,
            hunks: Vec::new(),
            line_stat: None,
        };
        let opts =
            DiffOptions::default().with_whitespace(crate::diff::WhitespaceMode::ignore_all_space());
        assert!(!include_file_in_diff(&file, &opts));
    }

    #[test]
    fn include_file_omits_ws_only_even_when_content_changed_false() {
        let oid = ObjectId::from_hex("0000000000000000000000000000000000000001").unwrap();
        let file = FileDiff {
            path: "x.txt".into(),
            old_path: None,
            status: DiffStatus::Modified,
            old_mode: Some("100644".into()),
            new_mode: Some("100644".into()),
            old_oid: oid,
            new_oid: oid,
            binary: false,
            old_size: 0,
            new_size: 0,
            content_changed: false,
            old_encoding_lossy: false,
            new_encoding_lossy: false,
            hunks: Vec::new(),
            line_stat: None,
        };
        let opts =
            DiffOptions::default().with_whitespace(crate::diff::WhitespaceMode::ignore_all_space());
        assert!(!include_file_in_diff(&file, &opts));
    }

    #[test]
    fn include_file_keeps_mode_only_under_whitespace() {
        let oid = ObjectId::from_hex("0000000000000000000000000000000000000001").unwrap();
        let file = FileDiff {
            path: "x.txt".into(),
            old_path: None,
            status: DiffStatus::Modified,
            old_mode: Some("100644".into()),
            new_mode: Some("100755".into()),
            old_oid: oid,
            new_oid: oid,
            binary: false,
            old_size: 0,
            new_size: 0,
            content_changed: false,
            old_encoding_lossy: false,
            new_encoding_lossy: false,
            hunks: Vec::new(),
            line_stat: None,
        };
        let opts =
            DiffOptions::default().with_whitespace(crate::diff::WhitespaceMode::ignore_all_space());
        assert!(include_file_in_diff(&file, &opts));
    }

    #[test]
    fn include_file_keeps_whitespace_only_rename() {
        let file = FileDiff {
            path: "new.txt".into(),
            old_path: Some("old.txt".into()),
            status: DiffStatus::Renamed,
            old_mode: Some("100644".into()),
            new_mode: Some("100644".into()),
            old_oid: ObjectId::from_hex("0000000000000000000000000000000000000001").unwrap(),
            new_oid: ObjectId::from_hex("0000000000000000000000000000000000000001").unwrap(),
            binary: false,
            old_size: 0,
            new_size: 0,
            content_changed: false,
            old_encoding_lossy: false,
            new_encoding_lossy: false,
            hunks: Vec::new(),
            line_stat: None,
        };
        let opts =
            DiffOptions::default().with_whitespace(crate::diff::WhitespaceMode::ignore_all_space());
        assert!(include_file_in_diff(&file, &opts));
    }

    #[test]
    fn worktree_targets_have_no_stored_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (repo, _) =
            Repository::init(dir.path(), &crate::repo::InitOptions::default()).expect("init");
        for target in [
            DiffTarget::WorktreeVsHead,
            DiffTarget::WorktreeVsTree(ObjectId::zero()),
            DiffTarget::IndexVsHead,
            DiffTarget::WorktreeVsIndex,
        ] {
            let entries = stored_target_entries(&repo, &target, &[], &DiffOptions::default())
                .expect("no object reads");
            assert_eq!(entries, None, "{target:?}");
        }
    }

    #[test]
    fn limit_target_entries_applies_pathspecs_then_diff_filter() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (repo, _) =
            Repository::init(dir.path(), &crate::repo::InitOptions::default()).expect("init");
        let entry = |status: DiffStatus, path: &str| DiffEntry {
            status,
            old_path: (status != DiffStatus::Added).then(|| path.to_owned()),
            new_path: (status != DiffStatus::Deleted).then(|| path.to_owned()),
            old_mode: FileMode::REGULAR,
            new_mode: FileMode::REGULAR,
            old_oid: ObjectId::zero(),
            new_oid: ObjectId::zero(),
            score: None,
        };
        let entries = crate::diff::DiffEntriesResult {
            entries: vec![
                entry(DiffStatus::Added, "a.txt"),
                entry(DiffStatus::Deleted, "dir/b.txt"),
                entry(DiffStatus::Modified, "dir/c.rs"),
            ],
            ..Default::default()
        };
        let paths = |kept: Vec<DiffEntry>| -> Vec<String> {
            kept.iter()
                .map(|e| {
                    e.new_path
                        .clone()
                        .or(e.old_path.clone())
                        .unwrap_or_default()
                })
                .collect()
        };
        let all = DiffOptions::default();
        let kept = limit_target_entries(&repo, entries.clone(), &[], &all).expect("limit");
        assert_eq!(paths(kept.entries), ["a.txt", "dir/b.txt", "dir/c.rs"]);

        let kept =
            limit_target_entries(&repo, entries.clone(), &["dir".to_owned()], &all).expect("dir");
        assert_eq!(paths(kept.entries), ["dir/b.txt", "dir/c.rs"]);

        let added_or_deleted = all.with_filter(Some("AD".parse().expect("filter")));
        let kept =
            limit_target_entries(&repo, entries.clone(), &[], &added_or_deleted).expect("filter");
        assert_eq!(paths(kept.entries), ["a.txt", "dir/b.txt"]);

        let kept = limit_target_entries(&repo, entries, &["dir".to_owned()], &added_or_deleted)
            .expect("both");
        assert_eq!(paths(kept.entries), ["dir/b.txt"]);
    }

    #[test]
    fn failed_revision_with_file_paths_keeps_revision_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (repo, _) =
            Repository::init(dir.path(), &crate::repo::InitOptions::default()).expect("init");
        let request = DiffRequest {
            positionals: vec!["unknown-revision".into()],
            pathspec_file: Some(vec!["selected.txt".into()]),
            ..DiffRequest::default()
        };
        let err = resolve_diff_request(&repo, None, &request).expect_err("unknown revision");
        assert!(
            matches!(err, crate::error::Error::Diff(DiffError::Arguments(ResolveDiffArgumentsError::UnresolvedRevision { spec, .. })) if spec == "unknown-revision")
        );
    }

    #[test]
    fn resolve_errors_staged_and_unstaged() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (repo, _) =
            crate::repo::Repository::init(dir.path(), &crate::repo::InitOptions::default())
                .expect("init");
        let request = DiffRequest {
            staged: true,
            unstaged: true,
            ..DiffRequest::default()
        };
        let err = resolve_diff_request(&repo, None, &request).unwrap_err();
        assert!(matches!(
            err,
            crate::error::Error::Diff(DiffError::Arguments(
                ResolveDiffArgumentsError::StagedAndUnstaged
            ))
        ));
    }
}
