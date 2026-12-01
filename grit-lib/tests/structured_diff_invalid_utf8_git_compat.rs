//! Issue #2596: staged structured diff for single-byte invalid UTF-8 edits.

use grit_lib::config::environment::RepositoryOptions;
use grit_lib::diff::{DiffOptions, DiffTarget, LineStat};
use grit_lib::porcelain::status::StatusOptions;
use grit_lib::progress::{CancelToken, NullProgress};
use grit_lib::repo::Repository;
use grit_test_support::git;
use std::process::Command;

fn git_cached_hunk_count(root: &std::path::Path) -> usize {
    let out = Command::new("git")
        .args(["diff", "--cached", "--", "file"])
        .current_dir(root)
        .output()
        .expect("git diff --cached");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| line.starts_with("@@"))
        .count()
}

fn git_cached_numstat(root: &std::path::Path) -> (usize, usize) {
    let out = Command::new("git")
        .args(["diff", "--cached", "--numstat"])
        .current_dir(root)
        .output()
        .expect("git numstat");
    let line = String::from_utf8(out.stdout).expect("utf8");
    let mut fields = line.split('\t');
    let ins: usize = fields.next().unwrap_or("0").parse().expect("ins");
    let del: usize = fields.next().unwrap_or("0").parse().expect("del");
    (ins, del)
}

#[test]
fn staged_invalid_utf8_byte_edit_matches_git() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main", "."]);
    git(root, &["config", "user.email", "fixture@example.invalid"]);
    git(root, &["config", "user.name", "Fixture"]);
    git(root, &["config", "commit.gpgsign", "false"]);
    std::fs::write(root.join("file"), b"\xfe\n").expect("write base");
    git(root, &["add", "--", "file"]);
    git(root, &["commit", "-qm", "base"]);
    std::fs::write(root.join("file"), b"\xff\n").expect("write staged");
    git(root, &["add", "--", "file"]);

    let (git_ins, git_del) = git_cached_numstat(root);
    assert_eq!((git_ins, git_del), (1, 1));
    let git_hunks = git_cached_hunk_count(root);
    assert_eq!(git_hunks, 1);

    let repo = Repository::discover(Some(root), &RepositoryOptions::empty()).expect("discover");
    assert!(
        repo.diff()
            .has_changes(
                &DiffTarget::IndexVsHead,
                &grit_lib::worktree::pathspec::Pathspec::entire_tree(
                    grit_lib::worktree::pathspec::PathspecGlobalFlags::default(),
                ),
                &DiffOptions::default(),
            )
            .expect("has_changes"),
        "staged invalid UTF-8 byte change must count as a change"
    );

    let status = repo
        .status()
        .run(
            &StatusOptions::default().with_write_index(false),
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("status");
    let files = repo
        .diff()
        .file_diffs_from_entries(status.staged, DiffOptions::default())
        .expect("file diffs");
    assert_eq!(files.len(), 1);
    let file = &files[0];
    assert_eq!(file.path, "file");
    assert!(file.content_changed);
    assert!(!file.binary);
    assert_eq!(file.hunks.len(), git_hunks);
    let stat = LineStat::from_hunks(&file.hunks);
    assert_eq!(
        stat,
        LineStat {
            insertions: git_ins,
            deletions: git_del,
        }
    );
}

#[test]
fn staged_utf8_context_with_invalid_byte_on_other_side_matches_git_numstat() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main", "."]);
    git(root, &["config", "user.email", "fixture@example.invalid"]);
    git(root, &["config", "user.name", "Fixture"]);
    git(root, &["config", "commit.gpgsign", "false"]);
    std::fs::write(root.join("file"), b"\xc3\xa9\nold\n").expect("write base");
    git(root, &["add", "--", "file"]);
    git(root, &["commit", "-qm", "base"]);
    std::fs::write(root.join("file"), b"\xc3\xa9\n\xff\n").expect("write staged");
    git(root, &["add", "--", "file"]);

    let (git_ins, git_del) = git_cached_numstat(root);
    assert_eq!((git_ins, git_del), (1, 1));

    let repo = Repository::discover(Some(root), &RepositoryOptions::empty()).expect("discover");
    let status = repo
        .status()
        .run(
            &StatusOptions::default().with_write_index(false),
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("status");
    let files = repo
        .diff()
        .file_diffs_from_entries(status.staged, DiffOptions::default())
        .expect("file diffs");
    let file = &files[0];
    let stat = LineStat::from_hunks(&file.hunks);
    assert_eq!(
        stat,
        LineStat {
            insertions: git_ins,
            deletions: git_del,
        }
    );
}
