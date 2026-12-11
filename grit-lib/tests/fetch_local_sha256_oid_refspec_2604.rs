//! Regression tests for issue #2604: local `fetch_from` with explicit SHA-256 object ID refspecs.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

use grit_lib::config::environment::RepositoryOptions;
use grit_lib::error::Error;
use grit_lib::objects::{HashAlgo, ObjectKind};
use grit_lib::progress::{CancelToken, NullProgress};
use grit_lib::refs::refspec::parse_push_refspec;
use grit_lib::refs::store::RefNameRef;
use grit_lib::remote::fetch_request::FetchRefspecError;
use grit_lib::remote::transfer::{FetchOptions, TagMode, TransferEndpoint, UpdateMode};
use grit_lib::remote::RemoteError;
use grit_lib::repo::{InitOptions, Repository};
use grit_test_support::{git, git_cmd, rev_parse};

fn sha256_git_supported(probe_root: &Path) -> bool {
    let init = git_cmd(&["init", "-q", "--object-format=sha256", "probe"])
        .in_dir(probe_root)
        .exec();
    if !init.ok() {
        return false;
    }
    let fmt = git_cmd(&["rev-parse", "--show-object-format"])
        .in_dir(&probe_root.join("probe"))
        .exec();
    fmt.ok() && fmt.stdout.trim() == "sha256"
}

#[test]
fn issue_2604_sha256_and_sha1_local_fetch_explicit_oid_refspecs_with_git() {
    let probe = tempfile::tempdir().expect("probe tempdir");
    assert!(
        sha256_git_supported(probe.path()),
        "system git must support --object-format=sha256"
    );

    for (format, expected_hex_len) in [("sha1", 40usize), ("sha256", 64usize)] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let source = tmp.path().join("source");
        let grit_client = tmp.path().join("grit-client");
        let git_client = tmp.path().join("git-client");
        std::fs::create_dir_all(&source).expect("mkdir source");
        std::fs::create_dir_all(&grit_client).expect("mkdir grit-client");
        std::fs::create_dir_all(&git_client).expect("mkdir git-client");

        let obj_fmt = format!("--object-format={format}");
        git(
            &source,
            &["init", "-q", "--initial-branch=main", &obj_fmt, "."],
        );
        std::fs::write(source.join("a.txt"), "one\n").expect("write a.txt");
        git(&source, &["add", "a.txt"]);
        git(&source, &["commit", "-qm", "initial"]);
        let c1_oid = rev_parse(&source, "HEAD");
        assert_eq!(c1_oid.to_hex().len(), expected_hex_len);

        std::fs::write(source.join("b.txt"), "two\n").expect("write b.txt");
        git(&source, &["add", "b.txt"]);
        git(&source, &["commit", "-qm", "second"]);
        let c2_oid = rev_parse(&source, "HEAD");
        assert_eq!(c2_oid.to_hex().len(), expected_hex_len);

        git(
            &grit_client,
            &["init", "-q", "--initial-branch=main", &obj_fmt, "."],
        );
        git(
            &git_client,
            &["init", "-q", "--initial-branch=main", &obj_fmt, "."],
        );

        let source_git = source.join(".git");
        let repo = Repository::discover(Some(&grit_client), &RepositoryOptions::empty())
            .expect("discover grit-client");

        // 1. `<oid>:` copies the requested commit without creating any destination ref.
        let mut opts = FetchOptions::default();
        opts.tags = TagMode::None;
        opts.refspecs = vec![format!("{c1_oid}:")];
        let outcome = repo
            .remotes()
            .fetch_from(
                TransferEndpoint::Local(&source_git),
                &mut opts,
                &mut NullProgress,
                &CancelToken::never(),
            )
            .unwrap_or_else(|e| panic!("{format}: `<oid>:` fetch failed: {e:?}"));

        assert!(
            repo.odb().exists(&c1_oid),
            "{format}: requested commit must exist in local ODB"
        );
        assert!(
            !repo.odb().exists(&c2_oid),
            "{format}: unrequested descendant commit must not be copied"
        );
        assert_eq!(outcome.updates.len(), 1);
        assert_eq!(outcome.updates[0].local_ref, None);
        assert_eq!(outcome.updates[0].new_oid, Some(c1_oid));
        assert_eq!(outcome.updates[0].mode, UpdateMode::NoChangeNeeded);

        // Cross-check against reference `git fetch --no-tags <src> <oid>:`
        git(
            &git_client,
            &[
                "fetch",
                "-q",
                "--no-tags",
                source_git.to_str().expect("utf8 path"),
                &format!("{c1_oid}:"),
            ],
        );

        for client_dir in [&grit_client, &git_client] {
            let cat = git_cmd(&["cat-file", "-e", &format!("{c1_oid}^{{commit}}")])
                .in_dir(client_dir)
                .exec();
            assert!(
                cat.ok(),
                "{format}: git cat-file failed in {}: {}",
                client_dir.display(),
                cat.stderr
            );
            let show_ref = git_cmd(&["show-ref"]).in_dir(client_dir).exec();
            assert!(
                !show_ref.ok() && show_ref.stdout.trim().is_empty(),
                "{format}: expected no destination refs in {}, got: {}",
                client_dir.display(),
                show_ref.stdout
            );
            let fsck = git_cmd(&["fsck", "--no-dangling"])
                .in_dir(client_dir)
                .exec();
            assert!(
                fsck.ok(),
                "{format}: git fsck failed in {}: {}",
                client_dir.display(),
                fsck.stderr
            );
        }

        // 2. `<oid>:refs/heads/imported` copies `c2_oid` and creates the destination branch.
        let mut opts_dst = FetchOptions::default();
        opts_dst.tags = TagMode::None;
        opts_dst.refspecs = vec![format!("{c2_oid}:refs/heads/imported")];
        let outcome_dst = repo
            .remotes()
            .fetch_from(
                TransferEndpoint::Local(&source_git),
                &mut opts_dst,
                &mut NullProgress,
                &CancelToken::never(),
            )
            .unwrap_or_else(|e| panic!("{format}: `<oid>:refs/heads/imported` failed: {e:?}"));

        assert_eq!(outcome_dst.updates[0].mode, UpdateMode::New);
        assert!(repo.odb().exists(&c2_oid));
        assert_eq!(
            repo.references()
                .resolve(RefNameRef::new("refs/heads/imported").expect("valid ref"))
                .expect("resolve imported"),
            c2_oid
        );
        assert_eq!(rev_parse(&grit_client, "refs/heads/imported"), c2_oid);

        // 3. `+<oid>:refs/heads/imported` force-updates the destination ref to `c1_oid`.
        let mut opts_force = FetchOptions::default();
        opts_force.tags = TagMode::None;
        opts_force.refspecs = vec![format!("+{c1_oid}:refs/heads/imported")];
        let outcome_force = repo
            .remotes()
            .fetch_from(
                TransferEndpoint::Local(&source_git),
                &mut opts_force,
                &mut NullProgress,
                &CancelToken::never(),
            )
            .unwrap_or_else(|e| panic!("{format}: `+<oid>:refs/heads/imported` failed: {e:?}"));

        assert_eq!(outcome_force.updates[0].mode, UpdateMode::Forced);
        assert_eq!(rev_parse(&grit_client, "refs/heads/imported"), c1_oid);

        let fsck = git_cmd(&["fsck", "--strict"]).in_dir(&grit_client).exec();
        assert!(
            fsck.ok(),
            "{format}: git fsck --strict failed: {}",
            fsck.stderr
        );
    }
}

#[test]
fn issue_2604_pure_library_oid_and_invalid_refspecs() {
    for algo in [HashAlgo::Sha1, HashAlgo::Sha256] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_dir = tmp.path().join("source");
        let dst_dir = tmp.path().join("client");
        let init_opts = InitOptions::default()
            .with_initial_branch("main")
            .with_object_format(algo);
        let (source, _) = Repository::init(&src_dir, &init_opts).expect("init source");
        let (_client_init, _) = Repository::init(&dst_dir, &init_opts).expect("init client");

        let blob = source
            .odb()
            .write(ObjectKind::Blob, b"payload\n")
            .expect("blob");
        let mut tree_raw = b"100644 file.txt\0".to_vec();
        tree_raw.extend_from_slice(blob.as_bytes());
        let tree = source
            .odb()
            .write(ObjectKind::Tree, &tree_raw)
            .expect("tree");
        let commit_raw = format!(
            "tree {tree}\n\
             author Example <example@example.invalid> 1700000000 +0000\n\
             committer Example <example@example.invalid> 1700000000 +0000\n\n\
             unreferenced commit\n"
        );
        // Intentionally not referenced by any branch or tag in `source`: explicit OID fetch
        // must still resolve `source_kind: ObjectId` without consulting advertised refs.
        let unreferenced_oid = source
            .odb()
            .write(ObjectKind::Commit, commit_raw.as_bytes())
            .expect("commit");
        assert_eq!(unreferenced_oid.to_hex().len(), algo.hex_len());

        let client = Repository::discover(Some(&dst_dir), &RepositoryOptions::empty())
            .expect("discover client");

        // Case-insensitive uppercase hex OID is also accepted as an exact object ID.
        let upper_hex = unreferenced_oid.to_hex().to_ascii_uppercase();
        let mut opts = FetchOptions::default();
        opts.tags = TagMode::None;
        opts.refspecs = vec![format!("{upper_hex}:")];
        client
            .remotes()
            .fetch_from(
                TransferEndpoint::Local(source.git_dir()),
                &mut opts,
                &mut NullProgress,
                &CancelToken::never(),
            )
            .unwrap_or_else(|e| panic!("{algo:?}: uppercase `<OID>:` failed: {e:?}"));
        assert!(client.odb().exists(&unreferenced_oid));

        // Negative exact OID `^<oid>` must be rejected for both SHA-1 and SHA-256.
        assert!(parse_push_refspec(&format!("^{unreferenced_oid}")).is_err());

        for bad_spec in [
            format!("^{unreferenced_oid}"),
            format!("{unreferenced_oid}:refs/heads/bad name"),
            "::".to_owned(),
        ] {
            let mut bad_opts = FetchOptions::default();
            bad_opts.tags = TagMode::None;
            bad_opts.refspecs = vec![bad_spec.clone()];
            let err = client
                .remotes()
                .fetch_from(
                    TransferEndpoint::Local(source.git_dir()),
                    &mut bad_opts,
                    &mut NullProgress,
                    &CancelToken::never(),
                )
                .expect_err("expected InvalidRefspec");
            assert!(
                matches!(
                    err,
                    Error::Remote(RemoteError::FetchRefspec(
                        FetchRefspecError::InvalidRefspec { .. }
                    ))
                ),
                "{algo:?}: unexpected error for '{bad_spec}': {err:?}"
            );
        }

        // Missing ordinary ref names still produce `SourceNotFound`.
        let mut missing_opts = FetchOptions::default();
        missing_opts.tags = TagMode::None;
        missing_opts.refspecs = vec!["missing-ref:".to_owned()];
        let missing_err = client
            .remotes()
            .fetch_from(
                TransferEndpoint::Local(source.git_dir()),
                &mut missing_opts,
                &mut NullProgress,
                &CancelToken::never(),
            )
            .expect_err("expected SourceNotFound");
        assert!(
            matches!(
                missing_err,
                Error::Remote(RemoteError::FetchRefspec(
                    FetchRefspecError::SourceNotFound { ref ref_name, .. }
                )) if ref_name == "missing-ref"
            ),
            "{algo:?}: unexpected error for missing ref: {missing_err:?}"
        );
    }
}
