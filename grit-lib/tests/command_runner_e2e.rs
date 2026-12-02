//! End-to-end CommandRunner coverage: hooks, filters, and commit abort.

#![cfg(unix)]

use grit_lib::command_runner::hooks::{run_hook_opts, HookError, RunHookOptions};
use grit_lib::command_runner::{RecordedResponse, RecordingRunner};
use grit_lib::config::environment::{Environment, RepositoryOptions};
use grit_lib::error::FilterError;
use grit_lib::porcelain::add::StageOptions;
use grit_lib::porcelain::commit::CommitRequest;
use grit_lib::progress::NullProgress;
use grit_lib::repo::Repository;
use grit_lib::worktree::crlf::run_filter;
use std::fs;
use std::path::Path;
use std::process::Command;

fn init_repo(root: &Path) -> Repository {
    assert!(Command::new("git")
        .args(["init", "-q", "-b", "main"])
        .current_dir(root)
        .status()
        .expect("git init")
        .success());
    let git_dir = root.join(".git");
    fs::create_dir_all(git_dir.join("hooks")).expect("hooks dir");
    let mut env = Environment::empty();
    env.cwd = root.to_path_buf();
    Repository::open(
        &git_dir,
        &RepositoryOptions::with_environment(env).with_work_tree(root.to_path_buf()),
    )
    .expect("open")
}

#[test]
fn system_hook_receives_stdin_on_pre_push() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let _repo = init_repo(tmp.path());
    let hook = tmp.path().join(".git/hooks/pre-push");
    fs::write(&hook, "#!/bin/sh\ncat >.git/hook-stdin.txt\n").expect("write hook");
    let mut perms = fs::metadata(&hook).expect("meta").permissions();
    use std::os::unix::fs::PermissionsExt;
    perms.set_mode(0o755);
    fs::set_permissions(&hook, perms).expect("chmod");

    let config = _repo.config().snapshot().expect("config");
    let stdin_data = b"expected hook stdin\n";
    let result = run_hook_opts(
        Some(&_repo),
        "pre-push",
        &[],
        config.as_ref(),
        RunHookOptions::default().with_stdin_data(Some(stdin_data)),
    )
    .expect("run hook");
    assert!(result.is_ok());

    let captured = fs::read(tmp.path().join(".git/hook-stdin.txt")).expect("read capture");
    assert_eq!(captured, stdin_data);
}

#[test]
fn create_commit_aborts_on_pre_commit_hook_failure() {
    let tmp = tempfile::tempdir().expect("tempdir");
    assert!(Command::new("git")
        .args(["init", "-q", "-b", "main"])
        .current_dir(tmp.path())
        .status()
        .expect("git init")
        .success());
    fs::write(
        tmp.path().join(".git/config"),
        "[core]\n\trepositoryformatversion = 0\n[hook \"hc\"]\n\tcommand = exit 7\n\tevent = pre-commit\n",
    )
    .expect("config");

    let runner = RecordingRunner::always_success();
    runner.push_response(RecordedResponse::Exit(7));

    let mut env = Environment::empty();
    env.cwd = tmp.path().to_path_buf();
    let opts = RepositoryOptions::with_environment(env).with_command_runner(runner);
    let repo = Repository::open(
        &tmp.path().join(".git"),
        &&opts.clone().with_work_tree(tmp.path()),
    )
    .expect("open");

    fs::write(tmp.path().join("f.txt"), b"data\n").expect("write");
    repo.index()
        .stage(
            &StageOptions::default(),
            &mut NullProgress,
            &grit_lib::progress::CancelToken::never(),
        )
        .expect("stage");

    let ident = "T <t@t> 1 +0000".to_string();
    let err = repo
        .commits()
        .create_staged(
            &{
                let mut req = CommitRequest::new("msg");
                req.author = Some(ident.parse().expect("signature"));
                req.committer = Some(ident.parse().expect("signature"));
                req.allow_empty = false;
                req.sign_override = None;
                req.amend = false;
                req.assume_worktree_synced = false;
                req
            },
            &mut NullProgress,
            &grit_lib::progress::CancelToken::never(),
        )
        .expect_err("commit should fail");
    assert!(matches!(
        err,
        grit_lib::error::Error::Hook(HookError::Failed { .. })
    ));
}

#[test]
fn commit_msg_configured_hook_receives_editmsg_path_argument() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(tmp.path());
    fs::write(
        tmp.path().join("probe.sh"),
        "#!/bin/sh\nprintf 'argc=%s arg=<%s>\\n' \"$#\" \"$1\" >&2\nexit 1\n",
    )
    .expect("probe");
    let mut perms = fs::metadata(tmp.path().join("probe.sh"))
        .expect("meta")
        .permissions();
    use std::os::unix::fs::PermissionsExt;
    perms.set_mode(0o755);
    fs::set_permissions(tmp.path().join("probe.sh"), perms).expect("chmod");
    fs::write(
        tmp.path().join(".git/config"),
        "[core]\n\
         \trepositoryformatversion = 0\n\
         [hook \"probe\"]\n\
         \tevent = commit-msg\n\
         \tcommand = sh ./probe.sh\n",
    )
    .expect("config");
    fs::write(tmp.path().join("a.txt"), b"x\n").expect("write");
    repo.index()
        .stage(
            &StageOptions::default(),
            &mut NullProgress,
            &grit_lib::progress::CancelToken::never(),
        )
        .expect("stage");

    let ident = "T <t@t> 1 +0000".to_string();
    let err = repo
        .commits()
        .create_staged(
            &{
                let mut req = CommitRequest::new("hello commit");
                req.author = Some(ident.parse().expect("signature"));
                req.committer = Some(ident.parse().expect("signature"));
                req.allow_empty = false;
                req.sign_override = None;
                req.amend = false;
                req.assume_worktree_synced = false;
                req
            },
            &mut NullProgress,
            &grit_lib::progress::CancelToken::never(),
        )
        .expect_err("commit-msg hook should refuse");
    let grit_lib::error::Error::Hook(HookError::Failed { output, .. }) = err else {
        panic!("expected hook failure, got {err:?}");
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("argc=1") && stderr.contains("arg=<.git/COMMIT_EDITMSG>"),
        "configured commit-msg hook must receive the message file: {stderr}"
    );
}

#[test]
fn commit_msg_hook_receives_editmsg_path_argument() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(tmp.path());
    let hook = tmp.path().join(".git/hooks/commit-msg");
    fs::write(
        &hook,
        "#!/bin/sh\nif [ \"$1\" != .git/COMMIT_EDITMSG ]; then exit 23; fi\n",
    )
    .expect("hook");
    let mut perms = fs::metadata(&hook).expect("meta").permissions();
    use std::os::unix::fs::PermissionsExt;
    perms.set_mode(0o755);
    fs::set_permissions(&hook, perms).expect("chmod");
    fs::write(tmp.path().join("a.txt"), b"x\n").expect("write");
    repo.index()
        .stage(
            &StageOptions::default(),
            &mut NullProgress,
            &grit_lib::progress::CancelToken::never(),
        )
        .expect("stage");

    let ident = "T <t@t> 1 +0000".to_string();
    repo.commits()
        .create_staged(
            &{
                let mut req = CommitRequest::new("hello commit");
                req.author = Some(ident.parse().expect("signature"));
                req.committer = Some(ident.parse().expect("signature"));
                req.allow_empty = false;
                req.sign_override = None;
                req.amend = false;
                req.assume_worktree_synced = false;
                req
            },
            &mut NullProgress,
            &grit_lib::progress::CancelToken::never(),
        )
        .expect("commit");

    let msg = fs::read_to_string(tmp.path().join(".git/COMMIT_EDITMSG")).expect("editmsg");
    assert!(msg.contains("hello commit"));
}

#[test]
fn recording_runner_clean_filter_failure_is_still_typed() {
    let runner = RecordingRunner::always_success();
    runner.push_response(RecordedResponse::Exit(9));
    let err = run_filter(runner.as_ref(), "false", b"payload", "file.txt").expect_err("fail");
    assert!(matches!(err, FilterError::Failed { status: 9 }));
}
