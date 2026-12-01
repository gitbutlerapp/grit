//! Status must not rewrite `.git/index` when optional locks are disabled (issue #2290).

mod support;

use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use grit_lib::config::environment::{Environment, RepositoryOptions};
use grit_lib::porcelain::status::{InterruptedRewrite, StatusOptions};
use grit_lib::progress::CancelToken;
use grit_lib::progress::NullProgress;
use grit_lib::repo::Repository;
use grit_test_support::git;

fn backdate_to_epoch(path: &Path) {
    let t = filetime::FileTime::from_unix_time(946_684_800, 0);
    filetime::set_file_mtime(path, t).expect("backdate");
}

fn split_index_repo_with_staged_change() -> (tempfile::TempDir, Repository, std::path::PathBuf) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo_root = tmp.path();
    git(repo_root, &["init", "-q", "-b", "main", "."]);
    git(repo_root, &["config", "user.email", "t@example.com"]);
    git(repo_root, &["config", "user.name", "Test"]);
    fs::write(repo_root.join("file.txt"), b"base\n").expect("write");
    git(repo_root, &["add", "file.txt"]);
    git(repo_root, &["commit", "-qm", "base"]);
    git(
        repo_root,
        &[
            "-c",
            "splitIndex.maxPercentChange=100",
            "update-index",
            "--split-index",
        ],
    );
    fs::write(repo_root.join("file.txt"), b"staged\n").expect("rewrite");
    git(
        repo_root,
        &["-c", "splitIndex.maxPercentChange=100", "add", "file.txt"],
    );
    let grit_repo = Repository::open(
        &repo_root.join(".git"),
        &RepositoryOptions::empty().with_work_tree(repo_root),
    )
    .expect("open grit repo");
    let shared = support::list_sharedindex_paths(grit_repo.git_dir())
        .into_iter()
        .next()
        .expect("sharedindex");
    (tmp, grit_repo, shared)
}

fn index_digest(path: &Path) -> String {
    let out = Command::new("sha256sum")
        .arg(path)
        .output()
        .expect("sha256sum");
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .expect("digest")
        .to_owned()
}

fn touch_tracked(repo_root: &Path) {
    let listing = git(repo_root, &["ls-files", "-z"]);
    for path in listing.split('\0').filter(|p| !p.is_empty()) {
        filetime::set_file_mtime(repo_root.join(path), filetime::FileTime::now()).expect("touch");
    }
}

fn repo_with_stale_index_stat(file_count: usize) -> (tempfile::TempDir, Repository) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo_root = tmp.path();
    git(repo_root, &["init", "-q", "-b", "main", "."]);
    git(repo_root, &["config", "user.email", "t@example.com"]);
    git(repo_root, &["config", "user.name", "Test"]);
    for i in 0..file_count {
        fs::write(repo_root.join(format!("f{i}.txt")), format!("{i}\n")).expect("write");
    }
    git(repo_root, &["add", "."]);
    git(repo_root, &["commit", "-qm", "init"]);
    std::thread::sleep(Duration::from_millis(1200));
    touch_tracked(repo_root);
    let grit_repo = Repository::open(
        &repo_root.join(".git"),
        &RepositoryOptions::empty().with_work_tree(repo_root),
    )
    .expect("open grit repo");
    (tmp, grit_repo)
}

#[test]
fn status_write_index_false_leaves_split_shared_index_bytes_and_mtime() {
    let (_tmp, grit_repo, shared_path) = split_index_repo_with_staged_change();
    let index_path = grit_repo.index().path();
    let digest_before = format!(
        "{} {}",
        index_digest(&index_path),
        index_digest(&shared_path)
    );
    backdate_to_epoch(&shared_path);
    backdate_to_epoch(&index_path);
    let index_mtime_before = fs::metadata(&index_path)
        .expect("index metadata")
        .modified()
        .expect("mtime");
    let shared_mtime_before = fs::metadata(&shared_path)
        .expect("shared metadata")
        .modified()
        .expect("mtime");

    let model = grit_repo
        .status()
        .run(
            &StatusOptions::default().with_write_index(false),
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("status");
    assert_eq!(model.staged.len(), 1);

    assert_eq!(
        format!(
            "{} {}",
            index_digest(&index_path),
            index_digest(&shared_path)
        ),
        digest_before
    );
    assert_eq!(
        fs::metadata(&index_path)
            .expect("index metadata")
            .modified()
            .expect("mtime"),
        index_mtime_before
    );
    assert_eq!(
        fs::metadata(&shared_path)
            .expect("shared metadata")
            .modified()
            .expect("mtime"),
        shared_mtime_before
    );
}

#[test]
fn status_write_index_true_freshens_split_shared_index_mtime_only() {
    let (_tmp, grit_repo, shared_path) = split_index_repo_with_staged_change();
    let index_path = grit_repo.index().path();
    let digest_before = format!(
        "{} {}",
        index_digest(&index_path),
        index_digest(&shared_path)
    );
    backdate_to_epoch(&shared_path);
    let index_mtime_before = fs::metadata(&index_path)
        .expect("index metadata")
        .modified()
        .expect("mtime");
    let shared_mtime_before = fs::metadata(&shared_path)
        .expect("shared metadata")
        .modified()
        .expect("mtime");

    let model = grit_repo
        .status()
        .run(
            &StatusOptions::default().with_write_index(true),
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("status");
    assert_eq!(model.staged.len(), 1);

    assert_eq!(
        format!(
            "{} {}",
            index_digest(&index_path),
            index_digest(&shared_path)
        ),
        digest_before
    );
    assert_eq!(
        fs::metadata(&index_path)
            .expect("index metadata")
            .modified()
            .expect("mtime"),
        index_mtime_before
    );
    assert!(
        fs::metadata(&shared_path)
            .expect("shared metadata")
            .modified()
            .expect("mtime")
            > shared_mtime_before,
        "write_index true must freshen shared split index mtime"
    );
}

#[test]
fn status_write_index_false_leaves_index_bytes_and_mtime() {
    let (_tmp, grit_repo) = repo_with_stale_index_stat(50);
    let index_path = grit_repo.index().path();
    let digest_before = index_digest(&index_path);
    let mtime_before = fs::metadata(&index_path)
        .expect("index metadata")
        .modified()
        .expect("mtime");

    let model = grit_repo
        .status()
        .run(
            &StatusOptions::default().with_write_index(false),
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("status");
    assert!(model.unstaged.is_empty());

    assert_eq!(index_digest(&index_path), digest_before);
    assert_eq!(
        fs::metadata(&index_path)
            .expect("index metadata")
            .modified()
            .expect("mtime"),
        mtime_before
    );
    assert!(
        !grit_repo.git_dir().join("index.lock").exists(),
        "read-only status must not create index.lock"
    );
}

#[test]
fn status_honors_git_optional_locks_zero_in_environment() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo_root = tmp.path();
    git(repo_root, &["init", "-q", "-b", "main", "."]);
    git(repo_root, &["config", "user.email", "t@example.com"]);
    git(repo_root, &["config", "user.name", "Test"]);
    for i in 0..50 {
        fs::write(repo_root.join(format!("f{i}.txt")), format!("{i}\n")).expect("write");
    }
    git(repo_root, &["add", "."]);
    git(repo_root, &["commit", "-qm", "init"]);
    std::thread::sleep(Duration::from_millis(1200));
    touch_tracked(repo_root);

    let env = Environment::from_vars(
        [(OsString::from("GIT_OPTIONAL_LOCKS"), OsString::from("0"))],
        repo_root.to_path_buf(),
    );
    let grit_repo =
        Repository::discover(Some(repo_root), &RepositoryOptions::with_environment(env))
            .expect("discover");
    let index_path = grit_repo.index().path();
    let digest_before = index_digest(&index_path);

    let _model = grit_repo
        .status()
        .run(
            &StatusOptions::default(),
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("status");

    assert_eq!(index_digest(&index_path), digest_before);
}

#[test]
fn grit_cli_no_optional_locks_leaves_index_unchanged() {
    let (_tmp, grit_repo) = repo_with_stale_index_stat(20);
    let repo_root = grit_repo.work_tree().expect("work tree");
    let index_path = grit_repo.index().path();
    let digest_before = index_digest(&index_path);

    let grit_bin = std::env::var("CARGO_BIN_EXE_grit")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../target/debug/grit")
        });
    let out = Command::new(&grit_bin)
        .arg("--no-optional-locks")
        .arg("status")
        .current_dir(repo_root)
        .output()
        .expect("grit status");
    assert!(
        out.status.success(),
        "grit status failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    assert_eq!(index_digest(&index_path), digest_before);
}

#[test]
fn status_read_only_reports_pending_rewrite_without_touching_journal() {
    use grit_lib::index::write_tree::write_tree_from_index;
    use grit_lib::index::{Index, IndexEntry};
    use grit_lib::objects::FileMode;
    use grit_lib::objects::{parse_commit, parse_tree, ObjectKind};
    use grit_lib::revwalk::history::{
        ApplyOptions, CommitEdit, CommitRewrite, HistoryEdits, RewriteOptions,
    };

    use support::{build_commit_dag, git_rev_parse, HistoryRepo};

    fn open_grit(wt: &Path) -> Repository {
        Repository::discover(Some(wt), &RepositoryOptions::empty()).expect("discover")
    }

    fn apply_opts() -> ApplyOptions {
        ApplyOptions::new(
            support::reflog_signature("Applier <apply@grit.test>"),
            "history rewrite",
        )
    }

    fn tree_plus_file(
        repo: &Repository,
        base_tree: grit_lib::objects::ObjectId,
        path: &str,
        content: &[u8],
    ) -> grit_lib::error::Result<grit_lib::objects::ObjectId> {
        let blob = repo.odb().write(ObjectKind::Blob, content)?;
        let raw = repo.odb().read(&base_tree)?;
        let mut index = Index::new();
        index.hash_algo = repo.odb().hash_algo();
        for entry in parse_tree(&raw.data)? {
            let name = String::from_utf8_lossy(&entry.name).into_owned();
            index.add_or_replace(IndexEntry::new(
                name.as_bytes().to_vec(),
                entry.oid,
                FileMode::new(entry.mode.bits()),
            ));
        }
        index.add_or_replace(
            IndexEntry::new(path.as_bytes().to_vec(), blob, FileMode::REGULAR)
                .with_size(content.len() as u32),
        );
        write_tree_from_index(repo.odb(), &index, "").map_err(Into::into)
    }

    let repo = HistoryRepo::init();
    let wt = repo.worktree();
    let oids = build_commit_dag(wt, &[("b", "a"), ("c", "b")], &[("c", "refs/heads/main")]);
    let grit = open_grit(wt);
    let target = oids["b"];
    let parent_tree = parse_commit(&grit.odb().read(&target).expect("read").data)
        .expect("parse")
        .tree;
    let new_tree =
        tree_plus_file(&grit, parent_tree, "rewritten-only.txt", b"from rewrite\n").expect("tree");
    let mut edits = HistoryEdits::new();
    edits.insert(
        target,
        CommitEdit::rewrite(
            CommitRewrite::default()
                .with_tree(new_tree)
                .with_message("tree change\n"),
        ),
    );
    let plan = grit
        .history()
        .plan_rewrite(
            &edits,
            &RewriteOptions::new(
                "Applier <apply@grit.test> 1 +0000"
                    .parse()
                    .expect("signature"),
            ),
        )
        .expect("plan");
    let tip_before = git_rev_parse(wt, "refs/heads/main").expect("tip");
    grit_lib::test_support::inject::set_test_inject_rewrite_apply_abort_after_refs(true);
    let _err = grit
        .history()
        .apply(
            &plan,
            &apply_opts(),
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect_err("injected abort");
    grit_lib::test_support::inject::set_test_inject_rewrite_apply_abort_after_refs(false);
    assert!(grit.history().apply_journal_active());
    assert_ne!(git_rev_parse(wt, "refs/heads/main"), Some(tip_before));

    let model = grit
        .status()
        .run(
            &StatusOptions::default().with_write_index(false),
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("status");
    assert_eq!(model.interrupted_rewrite, Some(InterruptedRewrite::Pending));
    assert!(grit.history().apply_journal_active());
}
