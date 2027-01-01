//! Issue #2613: `core.autocrlf` must not rewrite pseudo-binary blobs (Git `convert_is_binary`).

use std::fs;
use std::process::Command;

use grit_lib::config::environment::{Environment, RepositoryOptions};
use grit_lib::porcelain::add::StageOptions;
use grit_lib::progress::{CancelToken, NullProgress};
use grit_lib::remote::clone::{clone as clone_repo, CloneOptions};
use grit_lib::repo::Repository;
use grit_test_support::git;

fn git_cat_blob_size(repo: &std::path::Path, path: &str) -> u64 {
    let out = Command::new("git")
        .current_dir(repo)
        .args(["cat-file", "-s", &format!(":{path}")])
        .output()
        .expect("git cat-file -s");
    assert!(
        out.status.success(),
        "git cat-file -s failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .expect("size")
}

#[test]
fn add_with_autocrlf_keeps_control_byte_crlf_blob_like_git() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    git(root, &["init", "-q", "."]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "Test"]);
    git(root, &["config", "core.autocrlf", "true"]);
    fs::write(root.join("crlf.bin"), b"\x01\x02abc\r\n\x03\x04def\r\n").expect("write");

    git(root, &["add", "crlf.bin"]);
    assert_eq!(
        git_cat_blob_size(root, "crlf.bin"),
        14,
        "git baseline blob size"
    );
    git(root, &["rm", "-q", "--cached", "crlf.bin"]);

    let repo = Repository::open(
        &root.join(".git"),
        &RepositoryOptions::empty().with_work_tree(root),
    )
    .expect("open");
    repo.reload_config().expect("reload config");
    repo.index()
        .stage(
            &StageOptions::default(),
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("grit add");

    assert_eq!(
        git_cat_blob_size(root, "crlf.bin"),
        14,
        "grit add must keep CRLF bytes in the object database"
    );
}

#[test]
fn clone_with_autocrlf_keeps_control_byte_lf_blob_like_git() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).expect("mkdir");
    git(&src, &["init", "-q", "."]);
    git(&src, &["config", "user.email", "t@example.com"]);
    git(&src, &["config", "user.name", "Test"]);
    fs::write(src.join("ctrl.bin"), b"\x01\x02abc\n\x03\x04def\n").expect("write");
    git(&src, &["add", "."]);
    git(&src, &["commit", "-qm", "x"]);

    let git_dest = tmp.path().join("git-clone");
    let grit_dest = tmp.path().join("grit-clone");
    let src_url = format!(
        "file://{}",
        src.canonicalize().expect("canonical src").display()
    );
    git(
        &tmp.path(),
        &[
            "-c",
            "core.autocrlf=true",
            "clone",
            "-q",
            &src_url,
            git_dest.to_str().expect("utf8"),
        ],
    );

    let opts = CloneOptions::new(src_url, grit_dest.clone())
        .with_environment(Environment::empty())
        .with_config(vec![("core.autocrlf".to_owned(), "true".to_owned())]);
    clone_repo(opts, &mut NullProgress, &CancelToken::never(), None).expect("grit clone");

    let git_len = fs::metadata(git_dest.join("ctrl.bin"))
        .expect("git file")
        .len();
    let grit_len = fs::metadata(grit_dest.join("ctrl.bin"))
        .expect("grit file")
        .len();
    assert_eq!(git_len, 12);
    assert_eq!(grit_len, git_len, "checkout must not smudge LF to CRLF");
}
