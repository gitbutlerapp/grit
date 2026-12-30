//! CLI tests for `grit diff --stat`, `--numstat`, `--name-only`, `--name-status`.

use std::path::Path;
use std::process::Command;

use grit_test_support::cli_fixture::CliFixture;
use grit_test_support::{git, grit};
use unicode_width::UnicodeWidthStr;

#[test]
fn diff_detail_flags_conflict() {
    let fx = CliFixture::new();
    let out = grit(fx.path(), &["diff", "--stat", "--name-only"]);
    assert!(!out.ok());
    assert!(
        out.stderr.contains("cannot be used with") || out.stderr.contains("conflict"),
        "{}",
        out.dump("flags conflict")
    );
}

#[test]
fn diff_name_only_matches_git_bytes() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("f.txt"), b"a\n").expect("write");
    git(dir.path(), &["init"]);
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-m", "init"]);
    std::fs::write(dir.path().join("f.txt"), b"b\n").expect("write");
    let git_out = std::process::Command::new("git")
        .current_dir(dir.path())
        .args(["diff", "HEAD", "--name-only"])
        .output()
        .expect("git diff HEAD");
    let grit_init = grit(dir.path(), &["init"]);
    assert!(grit_init.ok(), "{}", grit_init.dump("grit init"));
    let grit_out = grit(dir.path(), &["diff", "--name-only"]);
    assert_eq!(
        String::from_utf8_lossy(&git_out.stdout),
        grit_out.stdout,
        "{}",
        grit_out.dump("grit diff --name-only")
    );
}

#[test]
fn diff_numstat_default_matches_against_head_after_rename() {
    let dir = tempfile::tempdir().expect("tempdir");
    let grit_init = grit(dir.path(), &["init"]);
    assert!(grit_init.ok(), "{}", grit_init.dump("grit init"));
    let body: String = (1..=10).map(|i| format!("line {i}\n")).collect();
    std::fs::write(dir.path().join("f.txt"), &body).expect("write");
    assert!(grit(dir.path(), &["add", "."]).ok(), "grit add");
    assert!(
        grit(dir.path(), &["commit", "-m", "init"]).ok(),
        "grit commit"
    );
    std::fs::rename(dir.path().join("f.txt"), dir.path().join("g.txt")).expect("rename");
    std::fs::write(dir.path().join("g.txt"), format!("{body}extra\n")).expect("write");
    let default = grit(dir.path(), &["diff", "--numstat"]);
    assert!(default.ok(), "{}", default.dump("default numstat"));
    let against = grit(dir.path(), &["diff", "--against", "HEAD", "--numstat"]);
    assert!(against.ok(), "{}", against.dump("against HEAD numstat"));
    assert_eq!(
        default.stdout, against.stdout,
        "default numstat should match --against HEAD"
    );
    assert!(
        default.stdout.contains("g.txt"),
        "rename target should appear: {:?}",
        default.stdout
    );
}

#[test]
fn diff_stat_empty_is_zero_bytes() {
    let fx = CliFixture::empty();
    for args in [
        &["diff", "--numstat"][..],
        &["diff", "--name-only"][..],
        &["diff", "--name-status"][..],
        &["diff", "--shortstat"][..],
        &["diff", "--stat"][..],
    ] {
        let out = grit(fx.path(), args);
        assert!(out.ok(), "{}: {}", args.join(" "), out.dump("empty diff"));
        assert!(
            out.stdout.is_empty(),
            "{} should emit no stdout when clean: {:?}",
            args.join(" "),
            out.stdout
        );
    }
}

#[test]
fn diff_stat_same_files_as_default_diff() {
    let fx = CliFixture::new();
    std::fs::write(fx.path().join("staged.txt"), b"a\n").expect("write");
    std::fs::write(fx.path().join("other.txt"), b"o\n").expect("write");
    git(fx.path(), &["add", "staged.txt", "other.txt"]);
    git(fx.path(), &["commit", "-m", "init"]);
    std::fs::write(fx.path().join("staged.txt"), b"b\n").expect("write");
    std::fs::write(fx.path().join("other.txt"), b"p\n").expect("write");
    git(fx.path(), &["add", "staged.txt"]);

    let default_json = grit(fx.path(), &["diff", "--json"]);
    assert!(default_json.ok(), "{}", default_json.dump("diff json"));
    let stat_json = grit(fx.path(), &["diff", "--stat", "--json"]);
    assert!(stat_json.ok(), "{}", stat_json.dump("diff --stat json"));

    let mut default_paths = paths_from_diff_json(&default_json.stdout);
    let mut stat_paths = paths_from_diff_json(&stat_json.stdout);
    default_paths.sort();
    stat_paths.sort();
    assert_eq!(
        default_paths, stat_paths,
        "default diff paths {default_paths:?} vs stat {stat_paths:?}"
    );
}

fn paths_from_diff_json(stdout: &str) -> Vec<String> {
    let v: serde_json::Value = serde_json::from_str(stdout).expect("json");
    v["files"]
        .as_array()
        .expect("files")
        .iter()
        .map(|f| f["path"].as_str().expect("path").to_string())
        .collect()
}

#[test]
fn diff_staged_stat_same_files_as_staged_diff() {
    let fx = CliFixture::new();
    std::fs::write(fx.path().join("staged.txt"), b"a\n").expect("write");
    std::fs::write(fx.path().join("unstaged.txt"), b"u\n").expect("write");
    git(fx.path(), &["add", "."]);
    git(fx.path(), &["commit", "-m", "init"]);
    std::fs::write(fx.path().join("staged.txt"), b"b\n").expect("write");
    std::fs::write(fx.path().join("unstaged.txt"), b"v\n").expect("write");
    git(fx.path(), &["add", "staged.txt"]);

    let staged_json = grit(fx.path(), &["diff", "--staged", "--json"]);
    assert!(staged_json.ok(), "{}", staged_json.dump("staged diff"));
    let stat_json = grit(fx.path(), &["diff", "--staged", "--stat", "--json"]);
    assert!(stat_json.ok(), "{}", stat_json.dump("staged stat"));

    let mut staged_paths = paths_from_diff_json(&staged_json.stdout);
    let mut stat_paths = paths_from_diff_json(&stat_json.stdout);
    staged_paths.sort();
    stat_paths.sort();
    assert_eq!(staged_paths, ["staged.txt"]);
    assert_eq!(staged_paths, stat_paths);
}

#[test]
fn diff_commit_stat_same_files_as_commit_diff() {
    let dir = tempfile::tempdir().expect("tempdir");
    let grit_init = grit(dir.path(), &["init"]);
    assert!(grit_init.ok(), "{}", grit_init.dump("init"));
    std::fs::write(dir.path().join("f.txt"), b"1\n").expect("write");
    assert!(grit(dir.path(), &["add", "f.txt"]).ok(), "add");
    assert!(
        grit(dir.path(), &["commit", "-m", "one"]).ok(),
        "commit one"
    );
    std::fs::write(dir.path().join("f.txt"), b"2\n").expect("write");
    assert!(grit(dir.path(), &["add", "f.txt"]).ok(), "add");
    assert!(
        grit(dir.path(), &["commit", "-m", "two"]).ok(),
        "commit two"
    );

    let patch_json = grit(dir.path(), &["diff", "HEAD~1", "--json"]);
    assert!(patch_json.ok(), "{}", patch_json.dump("commit diff"));
    let stat_json = grit(dir.path(), &["diff", "HEAD~1", "--stat", "--json"]);
    assert!(stat_json.ok(), "{}", stat_json.dump("commit stat"));

    let mut patch_paths = paths_from_diff_json(&patch_json.stdout);
    let mut stat_paths = paths_from_diff_json(&stat_json.stdout);
    patch_paths.sort();
    stat_paths.sort();
    assert_eq!(patch_paths, stat_paths);
    assert_eq!(patch_paths, ["f.txt"]);

    let value: serde_json::Value =
        serde_json::from_str(patch_json.stdout.trim()).expect("commit diff json");
    let keys: Vec<_> = value.as_object().expect("object").keys().cloned().collect();
    assert_eq!(keys, ["changed", "files"], "unexpected keys: {keys:?}");
}

/// Regression for issue #1655: default list formats must include staged and unstaged paths.
#[test]
fn diff_name_status_default_includes_staged_and_unstaged() {
    let fx = CliFixture::new();
    std::fs::write(fx.path().join("a.txt"), b"1\n").expect("write a");
    std::fs::write(fx.path().join("b.txt"), b"1\n").expect("write b");
    git(fx.path(), &["add", "."]);
    git(fx.path(), &["commit", "-m", "init"]);
    std::fs::write(fx.path().join("a.txt"), b"2\n").expect("edit a");
    git(fx.path(), &["add", "a.txt"]);
    std::fs::write(fx.path().join("b.txt"), b"2\n").expect("edit b unstaged");

    let out = grit(fx.path(), &["diff", "--name-status"]);
    assert!(out.ok(), "{}", out.dump("name-status"));
    let mut paths: Vec<_> = out
        .stdout
        .lines()
        .filter_map(|line| line.split('\t').nth(1))
        .map(str::to_string)
        .collect();
    paths.sort();
    assert_eq!(paths, ["a.txt", "b.txt"], "stdout={:?}", out.stdout);

    let against = grit(fx.path(), &["diff", "--against", "HEAD", "--name-status"]);
    assert!(against.ok(), "{}", against.dump("against HEAD"));
    assert_eq!(
        out.stdout, against.stdout,
        "default should match --against HEAD"
    );
}

/// Regression for issue #1703: path limits must not drop staged-only changes from default diff.
#[test]
fn diff_default_path_limit_includes_staged_only_change() {
    let fx = CliFixture::new();
    std::fs::write(fx.path().join("a.txt"), b"1\n").expect("write a");
    std::fs::write(fx.path().join("b.txt"), b"1\n").expect("write b");
    git(fx.path(), &["add", "."]);
    git(fx.path(), &["commit", "-m", "init"]);
    std::fs::write(fx.path().join("a.txt"), b"2\n").expect("edit a staged");
    git(fx.path(), &["add", "a.txt"]);
    std::fs::write(fx.path().join("b.txt"), b"2\n").expect("edit b unstaged");

    let full = grit(fx.path(), &["diff", "--json"]);
    assert!(full.ok(), "{}", full.dump("full diff"));
    let v: serde_json::Value = serde_json::from_str(&full.stdout).expect("json");
    assert!(v["changed"].as_bool().unwrap());
    let full_paths: Vec<_> = v["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["path"].as_str())
        .collect();
    assert_eq!(full_paths, ["a.txt", "b.txt"]);

    let a_only = grit(fx.path(), &["diff", "--json", "--", "a.txt"]);
    assert!(a_only.ok(), "{}", a_only.dump("a.txt json"));
    let a_v: serde_json::Value = serde_json::from_str(&a_only.stdout).expect("json a");
    assert!(
        a_v["changed"].as_bool().unwrap(),
        "staged-only a.txt: {a_v}"
    );
    assert_eq!(a_v["files"].as_array().unwrap().len(), 1);
    assert_eq!(a_v["files"][0]["path"], "a.txt");

    let a_exit = grit(fx.path(), &["diff", "--exit-code", "--", "a.txt"]);
    assert_eq!(a_exit.status, Some(1), "{}", a_exit.dump("a.txt exit-code"));

    let b_only = grit(fx.path(), &["diff", "--json", "--", "b.txt"]);
    assert!(b_only.ok(), "{}", b_only.dump("b.txt json"));
    let b_v: serde_json::Value = serde_json::from_str(&b_only.stdout).expect("json b");
    assert!(b_v["changed"].as_bool().unwrap());
    assert_eq!(b_v["files"][0]["path"], "b.txt");

    let a_name = grit(fx.path(), &["diff", "--name-status", "--", "a.txt"]);
    assert!(a_name.ok(), "{}", a_name.dump("a.txt name-status"));
    assert!(a_name.stdout.contains("a.txt"));
    assert!(!a_name.stdout.contains("b.txt"));
}

#[test]
fn diff_name_only_path_limit() {
    let fx = CliFixture::new();
    std::fs::write(fx.path().join("only.txt"), b"x\n").expect("write");
    std::fs::write(fx.path().join("other.txt"), b"y\n").expect("write");
    git(fx.path(), &["add", "only.txt", "other.txt"]);
    git(fx.path(), &["commit", "-m", "add only and other"]);
    std::fs::write(fx.path().join("only.txt"), b"xx\n").expect("write");
    std::fs::write(fx.path().join("other.txt"), b"yy\n").expect("write");
    let out = grit(fx.path(), &["diff", "only.txt", "--name-only"]);
    assert!(out.ok(), "{}", out.dump("path limit"));
    let lines: Vec<_> = out.stdout.lines().collect();
    assert_eq!(lines, ["only.txt"], "stdout={:?}", out.stdout);
}

#[cfg(unix)]
#[test]
fn revision_metadata_matches_git_with_missing_blob_content() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{symlink, PermissionsExt};

    for format in ["sha1", "sha256"] {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        git(root, &["init", &format!("--object-format={format}")]);
        let raw = std::ffi::OsStr::from_bytes(b"raw-\xff");
        for name in [
            std::ffi::OsStr::new("deleted"),
            std::ffi::OsStr::new("exec"),
            std::ffi::OsStr::new("type"),
            raw,
        ] {
            std::fs::write(root.join(name), b"before\n").expect("write");
        }
        for d in ["left", "right"] {
            std::fs::create_dir(root.join(d)).expect("mkdir");
            std::fs::write(root.join(d).join("leaf"), b"before\n").expect("write leaf");
        }
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "before"]);
        std::fs::remove_file(root.join("deleted")).expect("delete");
        std::fs::set_permissions(root.join("exec"), std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        std::fs::remove_file(root.join("type")).expect("remove");
        symlink("target", root.join("type")).expect("symlink");
        for name in [std::ffi::OsStr::new("added"), raw] {
            std::fs::write(root.join(name), b"after\n").expect("edit");
        }
        for d in ["left", "right"] {
            std::fs::write(root.join(d).join("leaf"), b"after\n").expect("edit leaf");
        }
        git(root, &["add", "-A"]);
        git(root, &["commit", "-qm", "after"]);
        git(root, &["fsck", "--strict"]);
        let expected: Vec<_> = ["--name-only", "--name-status"]
            .into_iter()
            .map(|flag| {
                let out = git(root, &["diff", "--no-renames", flag, "HEAD~1", "HEAD"]);
                (flag, out)
            })
            .collect();
        // Delete all blob objects after taking the Git oracle. Tree-only name
        // formats must still succeed, even through CLI argument/rendering glue.
        remove_loose_blobs(root);
        for (flag, expected) in expected {
            let out = grit(root, &["diff", "--no-renames", flag, "HEAD~1", "HEAD"]);
            assert!(out.ok(), "{}", out.dump("metadata without blobs"));
            assert_eq!(out.stdout, expected, "{format} {flag}");
            let json = grit(
                root,
                &["diff", "--no-renames", flag, "HEAD~1", "HEAD", "--json"],
            );
            assert!(json.ok(), "{}", json.dump("metadata JSON"));
            let value: serde_json::Value = serde_json::from_str(&json.stdout).expect("JSON");
            assert_eq!(value["files"].as_array().expect("files").len(), 7);
            let md = grit(
                root,
                &["diff", "--no-renames", flag, "HEAD~1", "HEAD", "--markdown"],
            );
            assert!(md.ok(), "{}", md.dump("metadata Markdown"));
            assert!(md.stdout.contains("exec"));
        }
    }
}

/// Remove every loose blob so any content read fails the command.
fn remove_loose_blobs(root: &std::path::Path) {
    let objects = git(
        root,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname) %(objecttype)",
        ],
    );
    for row in objects.lines() {
        let (oid, kind) = row.split_once(' ').expect("object row");
        if kind == "blob" {
            std::fs::remove_file(root.join(".git/objects").join(&oid[..2]).join(&oid[2..]))
                .expect("remove blob");
        }
    }
}

#[cfg(unix)]
#[test]
fn name_status_with_default_renames_reads_no_blobs_when_nothing_pairs() {
    use std::os::unix::ffi::OsStrExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    git(root, &["init", "-q"]);
    let names: Vec<std::path::PathBuf> = (0..40)
        .map(|i| std::path::PathBuf::from(format!("d{:02}/f{i:03}.txt", i % 8)))
        .chain([std::path::PathBuf::from(std::ffi::OsStr::from_bytes(
            b"raw-\xff",
        ))])
        .collect();
    for name in &names {
        if let Some(parent) = name.parent() {
            std::fs::create_dir_all(root.join(parent)).expect("mkdir");
        }
        std::fs::write(root.join(name), b"before\n").expect("write");
    }
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "base"]);
    for name in names.iter().step_by(3) {
        std::fs::write(root.join(name), b"after\n").expect("edit");
    }
    git(root, &["commit", "-qam", "edited"]);
    // Default rename detection, as in `git diff --name-status A B`.
    let expected = git(root, &["diff", "--name-status", "HEAD~1", "HEAD"]);
    assert_eq!(expected.lines().count(), 14);
    remove_loose_blobs(root);
    let out = grit(root, &["diff", "--name-status", "HEAD~1", "HEAD"]);
    assert!(out.ok(), "{}", out.dump("renames on, nothing to pair"));
    assert_eq!(out.stdout, expected);
    let json = grit(root, &["diff", "--name-status", "HEAD~1", "HEAD", "--json"]);
    assert!(json.ok(), "{}", json.dump("name-status JSON"));
    let value: serde_json::Value = serde_json::from_str(&json.stdout).expect("JSON");
    let files = value["files"].as_array().expect("files");
    assert_eq!(files.len(), 14);
    assert!(files.iter().all(|f| f["status"] == "modified"), "{value}");
}

#[test]
fn diff_stat_binary_shows_byte_sizes_like_git() {
    let dir = tempfile::tempdir().expect("tempdir");
    assert!(grit(dir.path(), &["init", "-b", "main"]).ok(), "init");
    std::fs::write(dir.path().join("bin.dat"), vec![0u8; 4096]).expect("write");
    assert!(
        grit(dir.path(), &["commit", "-m", "c1"]).ok(),
        "first commit"
    );
    std::fs::write(dir.path().join("bin.dat"), vec![0u8; 100]).expect("write");
    let git_stat = git(dir.path(), &["diff", "--stat"]);
    let grit_stat = grit(dir.path(), &["diff", "--stat"]);
    assert!(
        git_stat.contains("Bin 4096 -> 100 bytes"),
        "git: {git_stat:?}"
    );
    assert!(grit_stat.ok(), "{}", grit_stat.dump("grit diff --stat"));
    assert!(
        grit_stat.stdout.contains("Bin 4096 -> 100 bytes"),
        "{}",
        grit_stat.dump("grit diff --stat")
    );
    let json = grit(dir.path(), &["diff", "--stat", "--json"]);
    assert!(json.ok(), "{}", json.dump("stat json"));
    let value: serde_json::Value = serde_json::from_str(&json.stdout).expect("json");
    let file = &value["files"][0];
    assert_eq!(file["binary"], true);
    assert_eq!(file["old_size"], 4096);
    assert_eq!(file["new_size"], 100);
}

fn stat_pipe_display_column(line: &str) -> usize {
    let pipe = line.find('|').expect("stat line with bar");
    line[..pipe].width()
}

fn stat_file_lines<'a>(out: &'a str) -> Vec<&'a str> {
    out.lines()
        .filter(|line| line.contains('|') && !line.contains("changed"))
        .collect()
}

fn assert_stat_pipe_columns_match_git(repo: &Path, grit_args: &[&str], git_args: &[&str]) {
    let grit_out = grit(repo, grit_args);
    assert!(grit_out.ok(), "{}", grit_out.dump("grit stat"));
    let git_out = Command::new("git")
        .current_dir(repo)
        .env("COLUMNS", "200")
        .args(git_args)
        .output()
        .expect("git stat");
    assert!(
        git_out.status.success(),
        "git failed: {}",
        String::from_utf8_lossy(&git_out.stderr)
    );
    let git_s = String::from_utf8_lossy(&git_out.stdout);
    let grit_lines = stat_file_lines(&grit_out.stdout);
    let git_lines = stat_file_lines(&git_s);
    assert_eq!(
        grit_lines.len(),
        git_lines.len(),
        "line count grit={} git={}",
        grit_out.stdout,
        git_s
    );
    let grit_cols: Vec<_> = grit_lines
        .iter()
        .map(|line| stat_pipe_display_column(line))
        .collect();
    let git_cols: Vec<_> = git_lines
        .iter()
        .map(|line| stat_pipe_display_column(line))
        .collect();
    assert_eq!(
        grit_cols, git_cols,
        "grit cols {grit_cols:?} git {git_cols:?}"
    );
    assert!(
        grit_cols.windows(2).all(|pair| pair[0] == pair[1]),
        "grit stat pipes misaligned: {grit_cols:?}\n{}",
        grit_out.stdout
    );
}

fn init_wide_filename_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    assert!(grit(dir.path(), &["init", "-b", "main"]).ok(), "grit init");
    std::fs::write(dir.path().join("plain.txt"), b"a\n").expect("plain");
    std::fs::write(dir.path().join("日本語.txt"), b"b\n").expect("jp");
    std::fs::write(dir.path().join("emoji-😀.txt"), b"c\n").expect("emoji");
    std::fs::write(dir.path().join("café.txt"), b"d\n").expect("cafe");
    assert!(grit(dir.path(), &["commit", "-m", "files"]).ok(), "commit");
    dir
}

#[test]
fn stat_pipe_column_aligns_for_wide_filenames() {
    let dir = init_wide_filename_repo();
    assert_stat_pipe_columns_match_git(
        dir.path(),
        &["show", "HEAD", "--stat"],
        &[
            "-c",
            "core.quotepath=false",
            "show",
            "--stat",
            "--format=",
            "HEAD",
        ],
    );
    assert_stat_pipe_columns_match_git(
        dir.path(),
        &["log", "-n", "1", "--stat"],
        &[
            "-c",
            "core.quotepath=false",
            "log",
            "-1",
            "--stat",
            "--format=",
        ],
    );

    std::fs::write(dir.path().join("日本語.txt"), b"bb\n").expect("modify");
    assert_stat_pipe_columns_match_git(
        dir.path(),
        &["diff", "--stat"],
        &["-c", "core.quotepath=false", "diff", "--stat"],
    );

    assert!(
        grit(dir.path(), &["stash", "push", "-m", "wide"]).ok(),
        "stash push"
    );
    assert_stat_pipe_columns_match_git(
        dir.path(),
        &["stash", "show", "--stat"],
        &["-c", "core.quotepath=false", "stash", "show", "--stat"],
    );

    assert!(
        grit(dir.path(), &["branch", "feature", "main"]).ok(),
        "branch"
    );
    assert!(
        grit(dir.path(), &["checkout", "feature"]).ok(),
        "checkout feature"
    );
    std::fs::write(dir.path().join("plain.txt"), b"ahead\n").expect("ahead edit");
    assert!(
        grit(dir.path(), &["commit", "-m", "ahead commit"]).ok(),
        "ahead commit"
    );
    let shortlog = grit(dir.path(), &["shortlog", "--stat"]);
    assert!(shortlog.ok(), "{}", shortlog.dump("shortlog --stat"));
    let cols: Vec<_> = stat_file_lines(&shortlog.stdout)
        .iter()
        .map(|line| stat_pipe_display_column(line))
        .collect();
    assert!(
        cols.windows(2).all(|pair| pair[0] == pair[1]),
        "shortlog stat misaligned: {cols:?}\n{}",
        shortlog.stdout
    );
}

#[test]
fn diff_cached_stat_honors_binary_gitattribute() {
    let dir = tempfile::tempdir().expect("tempdir");
    git(dir.path(), &["init", "-q"]);
    std::fs::write(dir.path().join(".gitattributes"), "*.bin binary\n").expect("attrs");
    git(dir.path(), &["add", "."]);
    git(
        dir.path(),
        &[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@e",
            "commit",
            "-q",
            "-m",
            "base",
        ],
    );
    std::fs::write(dir.path().join("x.bin"), b"text\n").expect("write");
    git(dir.path(), &["add", "x.bin"]);
    let grit_out = grit(dir.path(), &["diff", "--cached", "--stat"]);
    assert!(
        grit_out.ok(),
        "{}",
        grit_out.dump("grit diff --cached --stat")
    );
    assert!(
        grit_out.stdout.contains("x.bin"),
        "{}",
        grit_out.dump("binary attr cached stat path")
    );
    assert!(
        grit_out.stdout.contains("Bin"),
        "{}",
        grit_out.dump("binary attr cached stat row")
    );
    let json = grit(dir.path(), &["diff", "--cached", "--stat", "--json"]);
    assert!(json.ok(), "{}", json.dump("cached stat json"));
    let value: serde_json::Value = serde_json::from_str(&json.stdout).expect("json");
    let file = &value["files"][0];
    assert_eq!(file["binary"], true);
    assert_eq!(file["path"], "x.bin");
    assert_eq!(value["totals"]["insertions"], 0);
    assert_eq!(value["totals"]["deletions"], 0);
}
