//! In a linked worktree of a reftable repository, `HEAD` lives in the worktree's stack and
//! branches in the common stack. An update through `HEAD` must write and log the branch in
//! the common stack, and log `HEAD` in the worktree stack.

mod support;

use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::Command;

use grit_lib::config::environment::RepositoryOptions;
use grit_lib::objects::ObjectId;
use grit_lib::refs::reflog::ReflogEntry;
use grit_lib::refs::reftable::{RefValue, ReftableStack, WriteOptions};
use grit_lib::refs::store::{
    Expected, RawRef, RefName, RefNameRef, RefStore, RefTransaction, RefUpdate, RefUpdateFlags,
    ReflogUpdate, ReftableRefStore,
};
use grit_lib::repo::{InitOptions, Repository};

fn oid(byte: u8) -> ObjectId {
    let mut bytes = [0u8; 20];
    bytes[19] = byte;
    ObjectId::from_bytes(&bytes).expect("oid")
}

fn log(message: &str) -> Option<ReflogUpdate> {
    Some(ReflogUpdate::new(
        "T <t@example.com>".to_owned(),
        message.to_owned(),
        time::OffsetDateTime::from_unix_timestamp(1_700_000_000).expect("time"),
    ))
}

fn commit(store: &dyn RefStore, update: RefUpdate) {
    let txn = RefTransaction::new().update(update).expect("txn");
    store
        .prepare(txn)
        .expect("prepare")
        .commit()
        .expect("commit");
}

fn newest(store: &dyn RefStore, name: &str) -> Option<ReflogEntry> {
    let mut last = None;
    store
        .for_each_reflog_entry(
            RefNameRef::new(name).expect("valid ref name"),
            true,
            &mut |e| {
                last = Some(e.clone());
                ControlFlow::Break(())
            },
        )
        .expect("reflog");
    last
}

/// Common git dir with `main` and `topic`, and a linked worktree `wt` on `main`.
fn linked_worktree(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    Repository::init(
        root,
        &InitOptions::new()
            .with_initial_branch("main")
            .with_ref_storage(grit_lib::refs::ref_storage::RefStorageFormat::Reftable),
    )
    .expect("init reftable");
    let common = root.join(".git").canonicalize().expect("common");
    let common_store = ReftableRefStore::open(common.clone()).expect("common store");
    commit(
        &common_store,
        RefUpdate::new(
            RefName::new("refs/heads/main").expect("valid ref name"),
            Some(RawRef::Direct(oid(1))),
        )
        .with_expected(Expected::Missing),
    );
    commit(
        &common_store,
        RefUpdate::new(
            RefName::new("refs/heads/topic").expect("valid ref name"),
            Some(RawRef::Direct(oid(2))),
        )
        .with_expected(Expected::Missing),
    );

    let wt_git_dir = common.join("worktrees").join("wt");
    fs::create_dir_all(wt_git_dir.join("reftable")).expect("worktree reftable");
    fs::write(wt_git_dir.join("reftable/tables.list"), "").expect("tables.list");
    fs::write(wt_git_dir.join("commondir"), "../..\n").expect("commondir");
    fs::write(
        wt_git_dir.join("gitdir"),
        root.join("wt/.git").display().to_string(),
    )
    .expect("gitdir");
    fs::write(wt_git_dir.join("HEAD"), "ref: refs/heads/.invalid\n").expect("HEAD stub");
    let wt_store = ReftableRefStore::open(wt_git_dir.clone()).expect("worktree store");
    commit(
        &wt_store,
        RefUpdate::new(
            RefName::new("HEAD").expect("valid ref name"),
            Some(RawRef::Symbolic("refs/heads/main".into())),
        )
        .with_expected(Expected::Missing)
        .with_flags(RefUpdateFlags::default().with_no_deref(true)),
    );
    let wt_checkout = root.join("wt");
    fs::create_dir_all(&wt_checkout).expect("worktree checkout");
    fs::write(
        wt_checkout.join(".git"),
        format!("gitdir: {}\n", wt_git_dir.display()),
    )
    .expect("worktree gitfile");
    (common, wt_git_dir, wt_checkout)
}

#[test]
fn head_update_in_linked_worktree_writes_and_logs_branch_in_common_stack() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (common, wt_git_dir, _) = linked_worktree(dir.path());
    let wt_store = ReftableRefStore::open(wt_git_dir.clone()).expect("worktree store");

    commit(
        &wt_store,
        RefUpdate::new(
            RefName::new("HEAD").expect("valid ref name"),
            Some(RawRef::Direct(oid(3))),
        )
        .with_expected(Expected::Oid(oid(1)))
        .with_reflog(log("commit: two")),
    );

    assert_eq!(
        wt_store
            .read_raw(RefNameRef::new("HEAD").expect("valid ref name"))
            .expect("HEAD"),
        Some(RawRef::Symbolic("refs/heads/main".to_owned()))
    );
    let common_store = ReftableRefStore::open(common.clone()).expect("common store");
    assert_eq!(
        common_store
            .read_raw(RefNameRef::new("refs/heads/main").expect("valid ref name"))
            .expect("main"),
        Some(RawRef::Direct(oid(3)))
    );
    let wt_stack = ReftableStack::open(&wt_git_dir).expect("worktree stack");
    assert!(
        wt_stack
            .lookup_ref("refs/heads/main")
            .expect("lookup")
            .is_none(),
        "the branch must not be written into the worktree stack"
    );

    for (store, name) in [(&wt_store, "HEAD"), (&common_store, "refs/heads/main")] {
        let entry = newest(store, name).unwrap_or_else(|| panic!("{name} has no reflog"));
        assert_eq!((entry.old_oid, entry.new_oid), (oid(1), oid(3)), "{name}");
        assert_eq!(entry.message, "commit: two", "{name}");
    }
}

#[test]
fn stale_head_update_in_linked_worktree_is_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (common, wt_git_dir, _) = linked_worktree(dir.path());
    let wt_store = ReftableRefStore::open(wt_git_dir).expect("worktree store");
    let txn = RefTransaction::new()
        .update(
            RefUpdate::new(
                RefName::new("HEAD").expect("valid ref name"),
                Some(RawRef::Direct(oid(3))),
            )
            .with_expected(Expected::Oid(oid(9)))
            .with_reflog(log("stale")),
        )
        .expect("txn");
    assert!(wt_store.prepare(txn).is_err(), "stale compare-and-swap");
    let common_store = ReftableRefStore::open(common).expect("common store");
    assert_eq!(
        common_store
            .read_raw(RefNameRef::new("refs/heads/main").expect("valid ref name"))
            .expect("main"),
        Some(RawRef::Direct(oid(1)))
    );
}

#[test]
fn linked_worktree_lists_shared_branch_refs_from_common_reftable_stack() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (_common, wt_git_dir, wt_checkout) = linked_worktree(dir.path());

    let primary =
        Repository::discover(Some(dir.path()), &RepositoryOptions::empty()).expect("open primary");
    let primary_list = primary.branches().list_simple().expect("primary branches");
    let primary_branches = primary_list
        .branches
        .iter()
        .map(|b| b.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(primary_branches, vec!["main", "topic"]);

    let linked = Repository::discover(Some(&wt_checkout), &RepositoryOptions::empty())
        .expect("open linked worktree");
    let linked_list = linked.branches().list_simple().expect("linked branches");
    let linked_branches = linked_list
        .branches
        .iter()
        .map(|b| b.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(linked_branches, primary_branches);

    let heads = linked
        .references()
        .list("refs/heads/")
        .expect("list heads in linked worktree");
    assert_eq!(heads.len(), 2);
    let main_oid = heads
        .iter()
        .find(|(name, _)| name.as_str() == "refs/heads/main")
        .map(|(_, oid)| *oid)
        .expect("main oid");
    let topic_oid = heads
        .iter()
        .find(|(name, _)| name.as_str() == "refs/heads/topic")
        .map(|(_, oid)| *oid)
        .expect("topic oid");
    assert_eq!(main_oid, oid(1));
    assert_eq!(topic_oid, oid(2));

    let mut wt_stack = ReftableStack::open(&wt_git_dir).expect("worktree stack");
    wt_stack
        .write_ref(
            "refs/heads/main",
            RefValue::Val1(oid(4)),
            None,
            &WriteOptions::default(),
        )
        .expect("duplicate main in worktree stack");
    let heads_after = linked
        .references()
        .list("refs/heads/")
        .expect("list after worktree-local update");
    let main_after = heads_after
        .iter()
        .find(|(name, _)| name.as_str() == "refs/heads/main")
        .map(|(_, oid)| *oid)
        .expect("main after");
    assert_eq!(
        main_after,
        oid(4),
        "worktree stack must override common stack for the same ref name"
    );

    let common_heads = Repository::discover(Some(dir.path()), &RepositoryOptions::empty())
        .expect("reopen primary")
        .references()
        .list("refs/heads/")
        .expect("primary heads");
    let common_main = common_heads
        .iter()
        .find(|(name, _)| name.as_str() == "refs/heads/main")
        .map(|(_, oid)| *oid)
        .expect("common main");
    assert_eq!(
        common_main,
        oid(1),
        "common stack is unchanged when only the worktree stack holds an override"
    );
}

#[test]
fn reftable_linked_worktree_branch_list_matches_git_for_each_ref() {
    if !support::require_reftable_git() {
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let primary = dir.path().join("primary");
    let linked = dir.path().join("linked");
    support::git(
        dir.path(),
        &[
            "init",
            "-q",
            "-b",
            "main",
            "--ref-format=reftable",
            "primary",
        ],
    );
    fs::write(primary.join("file"), "base\n").expect("file");
    support::git(&primary, &["add", "--", "file"]);
    support::git(
        &primary,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "base",
        ],
    );
    support::git(&primary, &["branch", "topic"]);
    support::git(
        &primary,
        &[
            "worktree",
            "add",
            "-qb",
            "attached",
            &linked.to_string_lossy(),
        ],
    );

    fn git_head_names(path: &Path) -> Vec<String> {
        let out = Command::new("git")
            .current_dir(path)
            .args(["for-each-ref", "--format=%(refname:short)", "refs/heads"])
            .output()
            .expect("git for-each-ref");
        assert!(
            out.status.success(),
            "git failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    }

    let git_names = git_head_names(&primary);
    assert_eq!(git_names, vec!["attached", "main", "topic"]);

    for path in [&primary, &linked] {
        let repo = Repository::discover(Some(path), &RepositoryOptions::empty()).expect("discover");
        let grit_names = repo
            .branches()
            .list_simple()
            .expect("list")
            .branches
            .into_iter()
            .map(|b| b.name)
            .collect::<Vec<_>>();
        assert_eq!(grit_names, git_names, "branch list from {}", path.display());
    }
}
