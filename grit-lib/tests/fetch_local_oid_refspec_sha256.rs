//! Local fetch with an explicit SHA-256 object-id refspec (`<oid>:`).

use grit_lib::config::environment::RepositoryOptions;
use grit_lib::objects::odb::Odb;
use grit_lib::objects::HashAlgo;
use grit_lib::progress::{CancelToken, NullProgress};
use grit_lib::remote::transfer::{FetchOptions, TagMode, TransferEndpoint};
use grit_lib::repo::Repository;
use grit_test_support::{git, git_cmd, git_supports_sha256, rev_parse};

#[test]
fn local_fetch_sha256_object_id_refspec_copies_without_ref() {
    if !git_supports_sha256() {
        return;
    }
    let root = tempfile::tempdir().expect("tempdir");
    let source = root.path().join("source");
    let client = root.path().join("client");
    std::fs::create_dir_all(&source).expect("source dir");
    std::fs::create_dir_all(&client).expect("client dir");
    git(
        &source,
        &[
            "init",
            "-q",
            "--initial-branch=main",
            "--object-format=sha256",
            ".",
        ],
    );
    git(
        &client,
        &[
            "init",
            "-q",
            "--initial-branch=main",
            "--object-format=sha256",
            ".",
        ],
    );
    git(&source, &["commit", "-q", "--allow-empty", "-m", "initial"]);

    let oid = rev_parse(&source, "HEAD");
    assert_eq!(oid.to_hex().len(), 64);

    let mut opts = FetchOptions::default();
    opts.tags = TagMode::None;
    opts.refspecs = vec![format!("{}:", oid.to_hex())];

    Repository::discover(Some(&client), &RepositoryOptions::from_process())
        .expect("open client")
        .remotes()
        .fetch_from(
            TransferEndpoint::Local(&source.join(".git")),
            &mut opts,
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("fetch oid refspec");

    let git_dir = client.join(".git");
    let odb = Odb::new(&git_dir.join("objects")).with_config_git_dir(git_dir);
    assert_eq!(odb.hash_algo(), HashAlgo::Sha256);
    assert!(
        odb.exists(&oid),
        "commit object should exist after oid-only local fetch"
    );

    assert!(
        !git_cmd(&["show-ref"]).in_dir(&client).exec().ok(),
        "oid-only fetch should not create refs under refs/"
    );

    git(&client, &["fsck", "--no-dangling"]);
    git(
        &client,
        &["cat-file", "-e", &format!("{}^{{commit}}", oid.to_hex())],
    );
}
