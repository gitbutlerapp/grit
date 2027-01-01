//! Stash must keep worktree content for paths removed from the index with `rm --cached` (issue #2612).

use grit_lib::config::environment::RepositoryOptions;
use grit_lib::progress::{CancelToken, NullProgress};
use grit_lib::repo::Repository;
use grit_lib::stash::{StashApplyOptions, StashMode, StashPushOptions};
use grit_test_support::{git, git_cmd};
use std::fs;
use std::process::Command;
use tempfile::tempdir;

fn stash_options() -> StashPushOptions {
    StashPushOptions::new("T <t@e.com> 1000000000 +0000".parse().expect("signature"))
}

fn init_rm_cached_repo(dir: &std::path::Path, f_worktree: &str, base_worktree: &str) {
    git_cmd(&["init", "-q", "-b", "main"]).in_dir(dir).exec();
    git(dir, &["config", "user.email", "t@example.com"]);
    git(dir, &["config", "user.name", "T"]);
    fs::write(dir.join("f"), "one\n").expect("f");
    fs::write(dir.join("base"), "base\n").expect("base");
    git(dir, &["add", "."]);
    git(dir, &["commit", "-qm", "base"]);
    git(dir, &["rm", "-q", "--cached", "f"]);
    fs::write(dir.join("f"), f_worktree).expect("modify f");
    if !base_worktree.is_empty() {
        fs::write(dir.join("base"), base_worktree).expect("modify base");
    }
}

fn git_stash_show_stat(dir: &std::path::Path) -> String {
    git(
        dir,
        &["stash", "show", "--stat", "--format=%s", "stash@{0}"],
    )
}

#[test]
fn stash_rm_cached_worktree_content_preserved() {
    let dir = tempdir().expect("tempdir");
    init_rm_cached_repo(dir.path(), "mine\n", "two\n");

    let repo = Repository::discover(Some(dir.path()), &RepositoryOptions::empty()).expect("open");
    repo.stash()
        .push(&stash_options(), &mut NullProgress, &CancelToken::never())
        .expect("push")
        .expect("changes");

    let grit_show = git_stash_show_stat(dir.path());
    let git_ref_dir = tempdir().expect("ref");
    init_rm_cached_repo(git_ref_dir.path(), "mine\n", "two\n");
    git(git_ref_dir.path(), &["stash", "-q"]);
    let git_show = git_stash_show_stat(git_ref_dir.path());
    assert_eq!(
        grit_show.trim(),
        git_show.trim(),
        "stash W stat must match git (f shows as modified, not deleted)"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("f")).expect("f after push"),
        "one\n",
        "push resets worktree f to HEAD before pop"
    );

    repo.stash()
        .pop(
            0,
            &StashApplyOptions::default(),
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("pop");
    assert_eq!(
        fs::read_to_string(dir.path().join("f")).expect("f after pop"),
        "mine\n"
    );
    let fsck = git(dir.path(), &["fsck", "--strict"]);
    assert!(
        !fsck.to_lowercase().contains("error"),
        "fsck must be clean:\n{fsck}"
    );
}

/// When `f` still matches `HEAD` after `rm --cached`, W must retain `f` (not record a deletion).
#[test]
fn stash_rm_cached_unchanged_worktree_still_in_w_tree() {
    let dir = tempdir().expect("tempdir");
    init_rm_cached_repo(dir.path(), "one\n", "two\n");

    let repo = Repository::discover(Some(dir.path()), &RepositoryOptions::empty()).expect("open");
    repo.stash()
        .push(&stash_options(), &mut NullProgress, &CancelToken::never())
        .expect("push")
        .expect("changes");

    let w_tree = git(dir.path(), &["rev-parse", "stash@{0}^{tree}"]);
    let ls_f = git(dir.path(), &["ls-tree", &w_tree.trim(), "f"]);
    assert!(
        ls_f.contains("blob"),
        "f must be present in stash W tree, got:\n{ls_f}"
    );
    let stat = git_stash_show_stat(dir.path());
    assert!(
        stat.contains("f"),
        "f must appear in stash stat (not omitted as delete-only):\n{stat}"
    );

    repo.stash()
        .pop(
            0,
            &StashApplyOptions::default(),
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("pop");
    assert_eq!(
        fs::read_to_string(dir.path().join("f")).expect("f after pop"),
        "one\n"
    );
}

#[test]
fn stash_staged_refuses_rm_cached_file_in_worktree() {
    let dir = tempdir().expect("tempdir");
    init_rm_cached_repo(dir.path(), "mine\n", "two\n");

    let repo = Repository::discover(Some(dir.path()), &RepositoryOptions::empty()).expect("open");
    let err = repo
        .stash()
        .push(
            &stash_options().with_mode(StashMode::StagedOnly),
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect_err("git refuses --staged");
    let msg = format!("{err}");
    assert!(
        msg.contains("already exists") || msg.contains("StagedPathExistsInWorktree"),
        "unexpected error: {msg}"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("f")).expect("f preserved"),
        "mine\n"
    );

    let ref_dir = tempdir().expect("git ref");
    init_rm_cached_repo(ref_dir.path(), "mine\n", "two\n");
    let git_status = Command::new("git")
        .args(["stash", "push", "--staged"])
        .current_dir(ref_dir.path())
        .output()
        .expect("git stash");
    assert_ne!(
        git_status.status.success(),
        true,
        "system git must refuse --staged while f is on disk"
    );
}

#[test]
fn stash_rm_cached_with_keep_index() {
    let dir = tempdir().expect("tempdir");
    init_rm_cached_repo(dir.path(), "mine\n", "two\n");
    git(dir.path(), &["add", "base"]);

    let repo = Repository::discover(Some(dir.path()), &RepositoryOptions::empty()).expect("open");
    repo.stash()
        .push(
            &stash_options().with_mode(StashMode::KeepIndex),
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("push")
        .expect("changes");

    let porcelain = git(dir.path(), &["status", "--porcelain"]);
    assert!(
        porcelain.contains("base"),
        "staged base should remain in index with --keep-index:\n{porcelain}"
    );
    repo.stash()
        .pop(
            0,
            &StashApplyOptions::default(),
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("pop");
    assert_eq!(
        fs::read_to_string(dir.path().join("f")).expect("f"),
        "mine\n"
    );
}

#[test]
fn stash_rm_cached_include_untracked_has_separate_u_commit() {
    let dir = tempdir().expect("tempdir");
    init_rm_cached_repo(dir.path(), "mine\n", "two\n");
    fs::write(dir.path().join("new.txt"), "new\n").expect("untracked");

    let repo = Repository::discover(Some(dir.path()), &RepositoryOptions::empty()).expect("open");
    repo.stash()
        .push(
            &stash_options().with_include_untracked(true),
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("push")
        .expect("changes");

    let grit_parents = git(
        dir.path(),
        &["rev-list", "--parents", "-n", "1", "stash@{0}"],
    );
    let git_ref_dir = tempdir().expect("ref");
    init_rm_cached_repo(git_ref_dir.path(), "mine\n", "two\n");
    fs::write(git_ref_dir.path().join("new.txt"), "new\n").unwrap();
    git(git_ref_dir.path(), &["stash", "-u", "-q"]);
    let git_parents = git(
        git_ref_dir.path(),
        &["rev-list", "--parents", "-n", "1", "stash@{0}"],
    );
    assert_eq!(
        grit_parents.split_whitespace().count(),
        git_parents.split_whitespace().count(),
        "parent count must match git\ngrit: {grit_parents}\ngit: {git_parents}"
    );
    let grit_u = grit_parents
        .split_whitespace()
        .nth(3)
        .expect("U parent on grit stash");
    let git_u = git_parents
        .split_whitespace()
        .nth(3)
        .expect("U parent on git stash");
    let grit_u_ls = git(dir.path(), &["ls-tree", "-r", "--name-only", grit_u]);
    let git_u_ls = git(git_ref_dir.path(), &["ls-tree", "-r", "--name-only", git_u]);
    assert!(
        grit_u_ls.contains("new.txt") && git_u_ls.contains("new.txt"),
        "new.txt belongs on U only\ngrit U:\n{grit_u_ls}\ngit U:\n{git_u_ls}"
    );
}
