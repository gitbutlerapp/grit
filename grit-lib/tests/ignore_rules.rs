//! Ignore rules and wildmatch integration (t0008, t3001, t3003): cross-check
//! [`IgnoreMatcher::check_path`] against system `git check-ignore`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use grit_lib::worktree::WorktreeError;
use std::process::Command;

use grit_lib::config::environment::{Environment, RepositoryOptions};
use grit_lib::index::Index;
use grit_lib::repo::Repository;
use grit_lib::worktree::ignore::{
    parse_sparse_patterns_from_blob, path_in_sparse_checkout, path_matches_sparse_pattern_list,
    submodule_containing_path, IgnoreMatch, IgnoreMatcher,
};
use grit_test_support::{git_cmd, unique_tmp};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

const AUTHOR: &str = "Ignore Test Author";
const EMAIL: &str = "ignore-test@example.com";
const DATE: &str = "1700000000 +0000";

struct GitCheckLine {
    ignored: bool,
    source: Option<String>,
    line: Option<usize>,
    pattern: Option<String>,
}

fn hermetic_git(home: &Path, repo: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .current_dir(repo)
        .args(args)
        .env("HOME", home)
        // CI runners export XDG_CONFIG_HOME, which would hide `$HOME/.config/git`.
        .env_remove("XDG_CONFIG_HOME")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", AUTHOR)
        .env("GIT_AUTHOR_EMAIL", EMAIL)
        .env("GIT_COMMITTER_NAME", AUTHOR)
        .env("GIT_COMMITTER_EMAIL", EMAIL)
        .env("GIT_AUTHOR_DATE", DATE)
        .env("GIT_COMMITTER_DATE", DATE)
        .output()
        .expect("spawn git")
}

fn git_check_ignore_verbose(
    home: &Path,
    repo: &Path,
    paths: &[&str],
    no_index: bool,
) -> HashMap<String, GitCheckLine> {
    let mut map = HashMap::new();
    for path in paths {
        let mut full_args = vec!["check-ignore", "-v", "-n"];
        if no_index {
            full_args.push("--no-index");
        }
        full_args.push("--");
        full_args.push(path);
        let out = git_cmd(&full_args)
            .env("HOME", home)
            .env_remove("XDG_CONFIG_HOME")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .in_dir(repo)
            .exec();
        let code = out.status.unwrap_or(-1);
        assert!(
            code == 0 || code == 1,
            "git check-ignore {path}: {}",
            out.dump("git")
        );
        map.extend(parse_git_check_ignore_output(&out.stdout));
    }
    map
}

fn parse_git_check_ignore_output(stdout: &str) -> HashMap<String, GitCheckLine> {
    let mut map = HashMap::new();
    for line in stdout.lines() {
        if line.is_empty() {
            continue;
        }
        let (meta, path) = line.split_once('\t').unwrap_or((line, ""));
        let path = path.trim_end_matches('\r').to_owned();
        if meta.starts_with("::") {
            map.insert(
                path,
                GitCheckLine {
                    ignored: false,
                    source: None,
                    line: None,
                    pattern: None,
                },
            );
            continue;
        }
        let parts: Vec<&str> = meta.rsplitn(3, ':').collect();
        if parts.len() != 3 {
            continue;
        }
        let [pattern, line_s, source] = [parts[0], parts[1], parts[2]];
        let negated = pattern.starts_with('!');
        map.insert(
            path,
            GitCheckLine {
                ignored: !negated,
                source: Some(source.to_owned()),
                line: Some(line_s.parse().expect("line number")),
                pattern: Some(pattern.to_owned()),
            },
        );
    }
    map
}

fn grit_check(
    repo: &Repository,
    matcher: &mut IgnoreMatcher,
    index: Option<&Index>,
    path: &str,
    is_dir: bool,
) -> (bool, Option<IgnoreMatch>) {
    matcher
        .check_path(repo, index, path, is_dir)
        .expect("check_path")
}

fn assert_match_eq(
    path: &str,
    git: &GitCheckLine,
    grit_ignored: bool,
    grit_match: &Option<IgnoreMatch>,
) {
    assert_eq!(
        grit_ignored, git.ignored,
        "ignored mismatch for {path}: grit={grit_ignored} git={}",
        git.ignored
    );
    if git.ignored {
        let m = grit_match.as_ref().expect("grit match metadata");
        let gsrc = git.source.as_ref().expect("git source");
        let grit_src = m.source.to_string();
        assert!(
            grit_src.ends_with(gsrc.trim_start_matches('/'))
                || gsrc.ends_with(&grit_src)
                || grit_src == *gsrc,
            "source mismatch for {path}: grit={grit_src} git={gsrc}"
        );
        assert_eq!(Some(m.line_number), git.line, "line mismatch for {path}");
        assert_eq!(
            Some(m.pattern_text.as_str()),
            git.pattern.as_deref(),
            "pattern mismatch for {path}"
        );
        if let Some(pat) = &git.pattern {
            assert_eq!(m.negative, pat.starts_with('!'), "negation flag for {path}");
        }
    } else if let Some(pat) = &git.pattern {
        // Git -v still attributes the negating rule when `-n` is set.
        let m = grit_match
            .as_ref()
            .expect("grit match metadata for negated non-match");
        assert!(m.negative, "expected negated match metadata for {path}");
        let gsrc = git.source.as_ref().expect("git source for negated match");
        let grit_src = m.source.to_string();
        assert!(
            grit_src.ends_with(gsrc.trim_start_matches('/'))
                || gsrc.ends_with(&grit_src)
                || grit_src == *gsrc,
            "source mismatch for {path}: grit={grit_src} git={gsrc}"
        );
        assert_eq!(Some(m.line_number), git.line, "line mismatch for {path}");
        assert_eq!(
            Some(m.pattern_text.as_str()),
            Some(pat.as_str()),
            "pattern mismatch for {path}"
        );
    } else {
        assert!(grit_match.is_none());
    }
}

struct T0008Repo {
    home: PathBuf,
    root: PathBuf,
}

impl T0008Repo {
    fn setup() -> Self {
        let home = unique_tmp("ignore", "home");
        let root = unique_tmp("ignore", "t0008");
        fs::create_dir_all(&home).expect("home");
        let global = home.join("global-excludes");
        fs::write(&global, "globalone\n!globaltwo\nglobalthree\n").expect("global excludes");

        assert!(
            hermetic_git(&home, &root, &["init"]).status.success(),
            "git init"
        );
        assert!(
            hermetic_git(
                &home,
                &root,
                &["config", "core.excludesfile", global.to_str().unwrap()]
            )
            .status
            .success(),
            "excludesfile"
        );
        assert!(
            hermetic_git(&home, &root, &["config", "core.autocrlf", "false"])
                .status
                .success(),
            "autocrlf"
        );

        fs::create_dir_all(root.join("a/b/ignored-dir")).expect("dirs");
        fs::create_dir_all(root.join("a/submodule")).expect("sub");
        fs::create_dir_all(root.join("b")).expect("b");

        if cfg!(unix) {
            std::os::unix::fs::symlink("../b", root.join("a/symlink")).ok();
        }

        let sub = root.join("a/submodule");
        assert!(
            hermetic_git(&home, &sub, &["init"]).status.success(),
            "sub init"
        );
        fs::write(sub.join("a"), b"a\n").expect("sub file");
        assert!(
            hermetic_git(&home, &sub, &["add", "a"]).status.success(),
            "sub add"
        );
        assert!(
            hermetic_git(&home, &sub, &["commit", "-m", "sub"])
                .status
                .success(),
            "sub commit"
        );

        fs::write(root.join(".gitignore"), "one\nignored-*\ntop-level-dir/\n")
            .expect("root gitignore");

        for dir in ["", "a"] {
            let base = if dir.is_empty() {
                root.clone()
            } else {
                root.join(dir)
            };
            fs::write(base.join("not-ignored"), b"").expect("not-ignored");
            fs::write(base.join("ignored-and-untracked"), b"").expect("iat");
            fs::write(base.join("ignored-but-in-index"), b"").expect("ibi");
        }

        assert!(
            hermetic_git(
                &home,
                &root,
                &[
                    "add",
                    "-f",
                    "ignored-but-in-index",
                    "a/ignored-but-in-index"
                ],
            )
            .status
            .success(),
            "force add"
        );

        fs::write(root.join("a/.gitignore"), "two*\n*three\n").expect("a gitignore");
        fs::write(
            root.join("a/b/.gitignore"),
            "four\nfive\n# comment\nsix\nignored-dir/\n\n!on*\n!two\n",
        )
        .expect("ab gitignore");
        fs::write(root.join("a/b/ignored-dir/.gitignore"), "seven\n").expect("idir gi");
        fs::write(root.join(".git/info/exclude"), "per-repo\n").expect("exclude");
        fs::create_dir_all(root.join("top-level-dir")).expect("tld");
        fs::write(root.join("top-level-dir/file"), b"").expect("tld file");

        assert!(
            hermetic_git(&home, &root, &["add", "a/submodule"])
                .status
                .success(),
            "add sub"
        );

        Self { home, root }
    }

    fn open_grit(&self) -> Repository {
        Repository::open(
            &self.root.join(".git"),
            &RepositoryOptions::empty().with_work_tree(&self.root),
        )
        .expect("open grit")
    }
}

fn t0008_corpus() -> Vec<(&'static str, bool)> {
    vec![
        ("non-existent", false),
        ("one", true),
        ("not-ignored", false),
        ("ignored-and-untracked", true),
        ("ignored-but-in-index", false),
        ("a/non-existent", false),
        ("a/one", true),
        ("a/not-ignored", false),
        ("a/ignored-and-untracked", true),
        ("a/ignored-but-in-index", false),
        ("a/two", true),
        ("a/athree", true),
        ("a/b/four", true),
        ("a/b/five", true),
        ("a/b/six", true),
        ("a/b/on", false),
        ("a/b/one", true),
        ("a/b/two", false),
        ("a/b/ignored-dir", true),
        ("a/b/ignored-dir/file", true),
        ("globalone", true),
        ("globaltwo", false),
        ("globalthree", true),
        ("per-repo", true),
        ("top-level-dir", true),
        ("top-level-dir/file", true),
    ]
}

#[test]
fn parse_git_check_ignore_verbose_format() {
    let stdout = "::\tnon-existent\n.gitignore:1:one\tone\n";
    let map = parse_git_check_ignore_output(stdout);
    assert!(map.get("non-existent").is_some_and(|l| !l.ignored));
    assert!(map.get("one").is_some_and(|l| l.ignored));
}

#[test]
fn t0008_check_path_matches_git_check_ignore_verbose() {
    let fx = T0008Repo::setup();
    let repo = fx.open_grit();
    let mut matcher = IgnoreMatcher::from_repository(&repo).expect("matcher");
    let index = repo
        .index()
        .load(&grit_lib::index::IndexLoadOptions::default())
        .ok();

    let paths: Vec<String> = t0008_corpus()
        .iter()
        .map(|(p, _)| (*p).to_owned())
        .collect();
    let path_refs: Vec<&str> = paths.iter().map(String::as_str).collect();

    let git_map = git_check_ignore_verbose(&fx.home, &fx.root, &path_refs, false);
    for (path, _expect) in t0008_corpus() {
        let git = git_map
            .get(path)
            .unwrap_or_else(|| panic!("git missing {path}"));
        let is_dir = path.ends_with('/') || fx.root.join(path).is_dir();
        let (ignored, m) = grit_check(&repo, &mut matcher, index.as_ref(), path, is_dir);
        assert_match_eq(path, git, ignored, &m);
    }

    let git_no_index = git_check_ignore_verbose(&fx.home, &fx.root, &path_refs, true);
    for (path, _) in t0008_corpus() {
        let git = git_no_index
            .get(path)
            .unwrap_or_else(|| panic!("git no-index missing {path}"));
        let is_dir = path.ends_with('/') || fx.root.join(path).is_dir();
        let (ignored, m) = grit_check(&repo, &mut matcher, None, path, is_dir);
        assert_match_eq(path, git, ignored, &m);
    }
}

#[test]
fn t0008_cli_exclude_precedence_over_gitignore() {
    let fx = T0008Repo::setup();
    let repo = fx.open_grit();
    let mut matcher = IgnoreMatcher::from_repository(&repo).expect("matcher");
    matcher.add_cli_excludes(&["!one".to_owned()]);

    // Git 2.43 lacks `check-ignore -x`; compare grit negation via `--exclude` file parity:
    // CLI `-x !one` is equivalent to adding a high-precedence rule.
    let paths = ["one", "a/one"];
    for path in paths {
        let (ignored, _) = grit_check(&repo, &mut matcher, None, path, false);
        assert!(!ignored, "{path} should be re-included by CLI !one");
    }
}

#[test]
fn t0008_symlinked_gitignore_emits_warning_and_is_skipped() {
    if !cfg!(unix) {
        return;
    }
    let root = unique_tmp("ignore", "symlink-gi");
    git_cmd(&["init"]).in_dir(&root).suc();
    fs::write(root.join("target"), b"x").expect("target");
    std::os::unix::fs::symlink("target", root.join(".gitignore")).expect("symlink");
    fs::write(root.join("ignored"), b"").expect("ignored");
    fs::write(root.join(".gitignore-real"), "ignored\n").expect("real");

    let repo = Repository::open(
        &root.join(".git"),
        &RepositoryOptions::empty().with_work_tree(&root),
    )
    .expect("open");
    let mut matcher = IgnoreMatcher::from_repository(&repo).expect("matcher");
    let (ignored, _) = matcher
        .check_path(&repo, None, "ignored", false)
        .expect("check");
    assert!(!ignored, "symlink .gitignore must not exclude (t0008)");
    let warnings = matcher.take_warnings();
    assert!(
        warnings.iter().any(|w| w.contains("symbolic links")),
        "expected symlink warning, got {warnings:?}"
    );
}

#[test]
fn sparse_helpers_match_git_sparse_checkout_non_cone() {
    let root = unique_tmp("ignore", "sparse");
    let home = unique_tmp("ignore", "home3");
    assert!(
        hermetic_git(&home, &root, &["init"]).status.success(),
        "init"
    );
    assert!(
        hermetic_git(&home, &root, &["sparse-checkout", "init", "--no-cone"])
            .status
            .success(),
        "sparse init"
    );
    assert!(
        hermetic_git(
            &home,
            &root,
            &["sparse-checkout", "set", "/*", "!/*/", "sub/"],
        )
        .status
        .success(),
        "sparse set"
    );

    let patterns_blob = fs::read_to_string(root.join(".git/info/sparse-checkout")).expect("read");
    let lines = parse_sparse_patterns_from_blob(&patterns_blob);

    let cases = [("a", true), ("deep/here", false)];
    for (path, want) in cases {
        let grit = path_in_sparse_checkout(path, &lines, None);
        assert_eq!(grit, want, "path_in_sparse_checkout {path}");
        let listed = path_matches_sparse_pattern_list(path, &lines);
        if path == "deep/here" {
            assert_eq!(listed, None, "undecided flat list for deep path");
        } else {
            assert_eq!(
                listed,
                Some(want),
                "path_matches_sparse_pattern_list {path}"
            );
        }
    }
    // `sub/` include line: cone parent walk vs flat list helper can differ; check inclusion only.
    assert!(path_in_sparse_checkout("sub/file", &lines, None));
}

#[test]
fn normalize_repo_relative_and_submodule_containing_path() {
    let fx = T0008Repo::setup();
    let repo = fx.open_grit();
    let index = repo
        .index()
        .load(&grit_lib::index::IndexLoadOptions::default())
        .expect("index");
    let sub = submodule_containing_path("a/submodule/x", &index);
    assert_eq!(sub.as_deref(), Some("a/submodule"));

    let cwd = fx.root.join("a");
    let rel = grit_lib::worktree::ignore::normalize_repo_relative(&repo, &cwd, "b/four")
        .expect("normalize");
    assert_eq!(rel, "a/b/four");
}

#[test]
fn normalize_repo_relative_missing_path_in_work_tree() {
    let fx = T0008Repo::setup();
    let repo = fx.open_grit();
    let rel = grit_lib::worktree::ignore::normalize_repo_relative(
        &repo,
        &fx.root,
        "nested/not-created-yet.txt",
    )
    .expect("missing paths under the work tree must normalize");
    assert_eq!(rel, "nested/not-created-yet.txt");
}

#[test]
fn t3001_exclude_from_and_per_directory_name() {
    let root = unique_tmp("ignore", "t3001");
    let home = unique_tmp("ignore", "home4");
    assert!(
        hermetic_git(&home, &root, &["init"]).status.success(),
        "init"
    );
    fs::write(root.join("custom-ignore"), "from-root\ncustom\n").expect("custom");
    fs::write(root.join("exclude-from"), "from-file\n").expect("ex");
    fs::create_dir_all(root.join("sub")).expect("sub");
    fs::write(root.join("sub/custom-ignore"), "sub-custom\n").expect("sub ci");
    fs::write(root.join("from-root"), b"").expect("touch");
    fs::write(root.join("from-file"), b"").expect("touch");
    fs::write(root.join("custom"), b"").expect("touch");
    fs::write(root.join("sub/custom"), b"").expect("touch");

    let repo = Repository::open(
        &root.join(".git"),
        &RepositoryOptions::empty().with_work_tree(&root),
    )
    .expect("open");
    let mut matcher = IgnoreMatcher::from_repository(&repo).expect("matcher");
    matcher.set_per_directory_name("custom-ignore");
    matcher
        .add_exclude_from_files(&[root.join("exclude-from")], &root)
        .expect("exclude-from");

    let cases: [(&str, bool); 4] = [
        ("from-root", true),
        ("from-file", true),
        ("custom", true),
        ("sub/custom", true),
    ];
    for (path, want) in cases {
        let (ignored, _) = grit_check(&repo, &mut matcher, None, path, false);
        assert_eq!(ignored, want, "{path}");
    }
    let _ = home;
}

#[test]
fn default_global_excludes_from_xdg_config_git_ignore() {
    let home = unique_tmp("ignore", "default-global-home");
    fs::create_dir_all(home.join(".config/git")).expect("config git");
    fs::write(home.join(".config/git/ignore"), "xdgignored*\n").expect("global ignore");

    let root = unique_tmp("ignore", "default-global-repo");
    assert!(
        hermetic_git(&home, &root, &["init"]).status.success(),
        "git init"
    );

    fs::write(root.join("a"), "a\n").expect("a");
    fs::write(root.join("xdgignored_a"), "b\n").expect("xdgignored_a");
    fs::create_dir_all(root.join("src")).expect("src");
    fs::write(root.join("src/xdgignored_b"), "c\n").expect("xdgignored_b");

    let mut env = Environment::empty();
    env.home = Some(home.as_os_str().to_os_string());
    env.cwd = root.clone();
    let options = RepositoryOptions::with_environment(env);
    let repo =
        Repository::open(&root.join(".git"), &options.clone().with_work_tree(&root)).expect("open");
    let mut matcher = IgnoreMatcher::from_repository(&repo).expect("matcher");

    for path in ["xdgignored_a", "src/xdgignored_b", "a"] {
        let git_map = git_check_ignore_verbose(&home, &root, &[path], false);
        let git = git_map.get(path).expect("git check-ignore");
        let (ignored, m) = grit_check(&repo, &mut matcher, None, path, false);
        assert_match_eq(path, git, ignored, &m);
    }
}

#[test]
fn default_global_excludes_from_xdg_config_home() {
    let home = unique_tmp("ignore", "xdg-home-only");
    let xdg = unique_tmp("ignore", "xdg-config-home");
    fs::create_dir_all(xdg.join("git")).expect("git dir");
    fs::write(xdg.join("git/ignore"), "xdgignored*\n").expect("global ignore");

    let root = unique_tmp("ignore", "xdg-env-repo");
    assert!(
        hermetic_git(&home, &root, &["init"]).status.success(),
        "git init"
    );
    fs::write(root.join("xdgignored_x"), "x\n").expect("file");

    let mut env = Environment::empty();
    env.home = Some(home.as_os_str().to_os_string());
    env.xdg_config_home = Some(xdg.display().to_string());
    env.cwd = root.clone();
    let repo = Repository::open(
        &root.join(".git"),
        &RepositoryOptions::with_environment(env).with_work_tree(root.clone()),
    )
    .expect("open");
    let mut matcher = IgnoreMatcher::from_repository(&repo).expect("matcher");

    let out = git_cmd(&["check-ignore", "-v", "-n", "xdgignored_x"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .in_dir(&root)
        .suc();
    let git_map = parse_git_check_ignore_output(&out.stdout);
    let git = git_map.get("xdgignored_x").expect("git");
    let (ignored, m) = grit_check(&repo, &mut matcher, None, "xdgignored_x", false);
    assert_match_eq("xdgignored_x", git, ignored, &m);
}

#[test]
fn t3003_crlf_gitignore_lines() {
    let root = unique_tmp("ignore", "crlf");
    git_cmd(&["init"]).in_dir(&root).suc();
    fs::write(root.join(".gitignore"), b"crlf\r\n").expect("crlf gi");
    fs::write(root.join("crlf"), b"").expect("file");

    let repo = Repository::open(
        &root.join(".git"),
        &RepositoryOptions::empty().with_work_tree(&root),
    )
    .expect("open");
    let mut matcher = IgnoreMatcher::from_repository(&repo).expect("matcher");
    let home = unique_tmp("ignore", "crlf-home");
    let out = git_cmd(&["check-ignore", "-v", "-n", "crlf"])
        .env("HOME", &home)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .in_dir(&root)
        .suc();
    let git_map = parse_git_check_ignore_output(&out.stdout);
    let git = git_map.get("crlf").expect("git");
    let (ignored, m) = grit_check(&repo, &mut matcher, None, "crlf", false);
    assert_match_eq("crlf", git, ignored, &m);
}

/// `!pkg/` re-includes only the directory entry; `*` still ignores files beneath it (issue #1650).
#[test]
fn negated_directory_only_does_not_reinclude_files_under_dir() {
    let home = unique_tmp("ignore", "1650-home");
    let root = unique_tmp("ignore", "1650-star-pkg");
    fs::create_dir_all(&home).expect("home");
    assert!(
        hermetic_git(&home, &root, &["init"]).status.success(),
        "git init"
    );
    fs::write(root.join(".gitignore"), "*\n!pkg/\n").expect("gitignore");
    fs::create_dir_all(root.join("pkg/sub")).expect("pkg/sub");
    fs::write(root.join("pkg/other.txt"), "b\n").expect("other");
    fs::write(root.join("pkg/sub/deep.txt"), "c\n").expect("deep");

    let repo = Repository::open(
        &root.join(".git"),
        &RepositoryOptions::empty().with_work_tree(&root),
    )
    .expect("open");
    let mut matcher = IgnoreMatcher::from_repository(&repo).expect("matcher");

    let paths = ["pkg/other.txt", "pkg/sub/deep.txt", "pkg"];
    let git_map = git_check_ignore_verbose(&home, &root, &paths, false);
    for path in paths {
        let git = git_map.get(path).expect("git check-ignore");
        let is_dir = path == "pkg";
        let (ignored, m) = grit_check(&repo, &mut matcher, None, path, is_dir);
        assert_match_eq(path, git, ignored, &m);
    }
}

#[test]
fn negated_directory_only_nested_gitignore() {
    let home = unique_tmp("ignore", "1650-nested-home");
    let root = unique_tmp("ignore", "1650-nested-vendor");
    fs::create_dir_all(&home).expect("home");
    assert!(
        hermetic_git(&home, &root, &["init"]).status.success(),
        "git init"
    );
    fs::create_dir_all(root.join("vendor/pkg/sub")).expect("tree");
    fs::write(root.join("vendor/.gitignore"), "*\n!.gitignore\n!pkg/\n").expect("vendor gitignore");
    fs::write(root.join("vendor/pkg/other.txt"), "b\n").expect("other");

    let repo = Repository::open(
        &root.join(".git"),
        &RepositoryOptions::empty().with_work_tree(&root),
    )
    .expect("open");
    let mut matcher = IgnoreMatcher::from_repository(&repo).expect("matcher");

    let path = "vendor/pkg/other.txt";
    let git_map = git_check_ignore_verbose(&home, &root, &[path], false);
    let git = git_map.get(path).expect("git check-ignore");
    let (ignored, m) = grit_check(&repo, &mut matcher, None, path, false);
    assert_match_eq(path, git, ignored, &m);
}

#[test]
fn negated_file_under_directory_glob_still_works() {
    let home = unique_tmp("ignore", "1650-control-home");
    let root = unique_tmp("ignore", "1650-control-keep");
    fs::create_dir_all(&home).expect("home");
    assert!(
        hermetic_git(&home, &root, &["init"]).status.success(),
        "git init"
    );
    fs::create_dir_all(root.join("pkg")).expect("pkg");
    fs::write(root.join(".gitignore"), "pkg/*\n!pkg/keep\n").expect("gitignore");
    fs::write(root.join("pkg/keep"), "k\n").expect("keep");
    fs::write(root.join("pkg/drop"), "d\n").expect("drop");

    let repo = Repository::open(
        &root.join(".git"),
        &RepositoryOptions::empty().with_work_tree(&root),
    )
    .expect("open");
    let mut matcher = IgnoreMatcher::from_repository(&repo).expect("matcher");

    for path in ["pkg/keep", "pkg/drop"] {
        let git_map = git_check_ignore_verbose(&home, &root, &[path], false);
        let git = git_map.get(path).expect("git check-ignore");
        let (ignored, m) = grit_check(&repo, &mut matcher, None, path, false);
        assert_match_eq(path, git, ignored, &m);
    }
}

/// A fresh repository holding `gitignores` (`(path, content)`) and empty `files`.
fn ignore_layout(name: &str, gitignores: &[(&str, &str)], files: &[&str]) -> (PathBuf, PathBuf) {
    let home = unique_tmp("ignore", &format!("{name}-home"));
    let root = unique_tmp("ignore", name);
    fs::create_dir_all(&home).expect("home");
    assert!(
        hermetic_git(&home, &root, &["init"]).status.success(),
        "git init"
    );
    for (path, content) in gitignores
        .iter()
        .copied()
        .chain(files.iter().map(|f| (*f, "")))
    {
        let path = root.join(path);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, content).expect("write");
    }
    (home, root)
}

/// A slash-free pattern matches only the queried path's basename; children of a directory it
/// matches are ignored only while that directory stays excluded, so a later `!name/` (or
/// `!sub/name/`) re-includes everything under it (issue #2168).
#[test]
fn negated_directory_reincludes_dir_matched_by_plain_pattern() {
    struct Case {
        name: &'static str,
        gitignores: &'static [(&'static str, &'static str)],
        /// `(path, is_dir, ignored)`
        checks: &'static [(&'static str, bool, bool)],
    }
    let cases = [
        Case {
            name: "2168-tags-negated",
            gitignores: &[(".gitignore", "tags\n!tags/\n")],
            checks: &[
                ("tags", true, false),
                ("tags/a.txt", false, false),
                ("src/tags", false, true),
                ("sub/tags/b.txt", false, false),
            ],
        },
        Case {
            name: "2168-tags-plain",
            gitignores: &[(".gitignore", "tags\n")],
            checks: &[
                ("tags", true, true),
                ("tags/a.txt", false, true),
                ("sub/tags/b.txt", false, true),
            ],
        },
        Case {
            name: "2168-perf-negated-dir",
            gitignores: &[("tools/perf/.gitignore", "perf\n!include/perf/\n")],
            checks: &[
                ("tools/perf/perf", false, true),
                ("tools/perf/include/perf", true, false),
                ("tools/perf/include/perf/file.h", false, false),
            ],
        },
        Case {
            name: "2168-perf-negated-file",
            gitignores: &[(".gitignore", "perf\n!include/perf/file.h\n")],
            checks: &[
                ("include/perf", true, true),
                ("include/perf/file.h", false, true),
            ],
        },
        Case {
            name: "2168-dir-only-then-plain-negation",
            gitignores: &[(".gitignore", "foo/\n!foo\n")],
            checks: &[
                ("foo", true, false),
                ("foo/sub", true, false),
                ("foo/sub/x", false, false),
            ],
        },
    ];
    for case in cases {
        let files: Vec<&str> = case
            .checks
            .iter()
            .filter(|(_, is_dir, _)| !is_dir)
            .map(|(path, _, _)| *path)
            .collect();
        let (home, root) = ignore_layout(case.name, case.gitignores, &files);
        let repo = open_at(&root);
        let mut matcher = IgnoreMatcher::from_repository(&repo).expect("matcher");
        let paths: Vec<&str> = case.checks.iter().map(|(path, _, _)| *path).collect();
        let git_map = git_check_ignore_verbose(&home, &root, &paths, true);
        for &(path, is_dir, expected) in case.checks {
            let (ignored, m) = grit_check(&repo, &mut matcher, None, path, is_dir);
            assert_eq!(ignored, expected, "{}: {path}", case.name);
            let git = git_map.get(path).expect("git check-ignore");
            assert_match_eq(path, git, ignored, &m);
        }
    }
}

/// The linux tree shapes from issue #2168: status lists the re-included directories and staging
/// everything indexes the files under them, as `git add -A` does.
#[test]
fn negated_directory_reincluded_files_are_listed_and_staged_like_git() {
    use grit_lib::porcelain::add::{StageMode, StageOptions};
    use grit_lib::porcelain::status::StatusOptions;
    use grit_lib::progress::NullProgress;

    let (home, root) = ignore_layout(
        "2168-linux-shapes",
        &[
            (".gitignore", "tags\n!tags/\n"),
            ("tools/perf/.gitignore", "perf\n!include/perf/\n"),
        ],
        &[
            "tags/a.txt",
            "scripts/tags",
            "tools/perf/perf",
            "tools/perf/include/perf/perf_dlfilter.h",
            "tools/testing/selftests/arm64/tags/Makefile",
            "tools/testing/selftests/arm64/tags/tags_test.c",
        ],
    );
    let repo = open_at(&root);

    assert_status_untracked_matches_git(&home, &root);
    let model = repo
        .status()
        .run(
            &StatusOptions::default(),
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("status");
    let grit_untracked: std::collections::BTreeSet<String> = model.untracked.into_iter().collect();
    let git_untracked: std::collections::BTreeSet<String> =
        git_lines(&home, &root, &["status", "--porcelain", "-unormal"])
            .iter()
            .filter_map(|l| l.strip_prefix("?? ").map(str::to_owned))
            .collect();
    assert!(git_untracked.contains("tags/"), "{git_untracked:?}");
    assert_eq!(grit_untracked, git_untracked, "status -unormal vs git");
    repo.index()
        .stage(
            &StageOptions {
                mode: StageMode::All,
                ..StageOptions::default()
            },
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("stage all");
    let tracked = git_lines(&home, &root, &["ls-files"]);
    let expected: std::collections::BTreeSet<String> = [
        ".gitignore",
        "tags/a.txt",
        "tools/perf/.gitignore",
        "tools/perf/include/perf/perf_dlfilter.h",
        "tools/testing/selftests/arm64/tags/Makefile",
        "tools/testing/selftests/arm64/tags/tags_test.c",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    assert_eq!(tracked, expected, "grit stage vs expected git add -A");
    let leftover = git_lines(&home, &root, &["ls-files", "-o", "--exclude-standard"]);
    assert!(
        leftover.is_empty(),
        "git still sees untracked: {leftover:?}"
    );
}

/// The issue #1912 fixture: `.gitignore` patterns whose case differs from the work tree.
fn ignorecase_fixture(name: &str, ignore_case: bool) -> (PathBuf, PathBuf) {
    let home = unique_tmp("ignore", &format!("{name}-home"));
    let root = unique_tmp("ignore", name);
    fs::create_dir_all(&home).expect("home");
    assert!(hermetic_git(&home, &root, &["init", "-q"]).status.success());
    let value = if ignore_case { "true" } else { "false" };
    assert!(
        hermetic_git(&home, &root, &["config", "core.ignorecase", value])
            .status
            .success()
    );
    fs::write(root.join(".gitignore"), "Build/\n*.LOG\n!keep.log\n").expect("gitignore");
    fs::create_dir_all(root.join("build")).expect("build");
    fs::create_dir_all(root.join("Sub")).expect("Sub");
    fs::write(root.join("Sub/.gitignore"), "*.Tmp\n").expect("nested gitignore");
    for file in [
        "build/x.o",
        "debug.log",
        "keep.log",
        "README",
        "Sub/a.tmp",
        "Sub/b.txt",
    ] {
        fs::write(root.join(file), "x\n").expect("file");
    }
    (home, root)
}

fn open_at(root: &Path) -> Repository {
    Repository::open(
        &root.join(".git"),
        &RepositoryOptions::empty().with_work_tree(root),
    )
    .expect("open")
}

fn git_lines(home: &Path, root: &Path, args: &[&str]) -> std::collections::BTreeSet<String> {
    let out = hermetic_git(home, root, args);
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_owned)
        .collect()
}

const ISSUE_1912_PATHS: [&str; 7] = [
    "build",
    "build/x.o",
    "debug.log",
    "keep.log",
    "README",
    "Sub/a.tmp",
    "Sub/b.txt",
];

fn assert_ignore_check_matches_git(home: &Path, root: &Path) {
    let repo = open_at(root);
    let index = repo
        .index()
        .load(&grit_lib::index::IndexLoadOptions::default())
        .expect("index");
    let paths: Vec<String> = ISSUE_1912_PATHS.iter().map(|p| (*p).to_owned()).collect();
    let checks = repo.ignore_check(&paths, &index).expect("ignore_check");
    let git_map = git_check_ignore_verbose(home, root, &ISSUE_1912_PATHS, false);
    for check in &checks {
        let git = git_map.get(&check.path).expect("git check-ignore line");
        assert_match_eq(check.path, git, check.ignored, &check.matched);
    }
}

fn assert_status_untracked_matches_git(home: &Path, root: &Path) {
    use grit_lib::porcelain::status::{StatusOptions, UntrackedMode};
    use grit_lib::progress::NullProgress;
    let repo = open_at(root);
    let model = repo
        .status()
        .run(
            &StatusOptions::default().with_untracked(UntrackedMode::All),
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("status");
    let grit: std::collections::BTreeSet<String> = model.untracked.into_iter().collect();
    let git = git_lines(home, root, &["ls-files", "-o", "--exclude-standard"]);
    assert_eq!(grit, git, "status untracked vs git ls-files -o");
}

fn assert_clean_ignored_matches_git(home: &Path, root: &Path) {
    use grit_lib::porcelain::clean::{CleanOptions, CleanScope};
    use grit_lib::progress::NullProgress;
    let repo = open_at(root);
    let outcome = repo
        .checkout()
        .clean(
            &CleanOptions::default()
                .with_directories(true)
                .with_scope(CleanScope::OnlyIgnored)
                .with_dry_run(true),
            &mut NullProgress,
        )
        .expect("clean dry run");
    let grit: std::collections::BTreeSet<String> = outcome
        .removed
        .iter()
        .map(|p| p.trim_end_matches('/').to_owned())
        .collect();
    let git: std::collections::BTreeSet<String> = git_lines(home, root, &["clean", "-ndX"])
        .iter()
        .filter_map(|l| l.strip_prefix("Would remove "))
        .map(|p| p.trim_end_matches('/').to_owned())
        .collect();
    assert_eq!(grit, git, "clean --only-ignored vs git clean -ndX");
}

fn issue_1912_expected_tracked(ignore_case: bool) -> std::collections::BTreeSet<String> {
    let mut expected: std::collections::BTreeSet<String> = [
        ".gitignore",
        "README",
        "keep.log",
        "Sub/.gitignore",
        "Sub/b.txt",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    if !ignore_case {
        expected.extend(["build/x.o", "debug.log", "Sub/a.tmp"].map(str::to_owned));
    }
    expected
}

#[test]
fn ignorecase_patterns_match_git_in_check_status_and_clean() {
    for ignore_case in [true, false] {
        let (home, root) = ignorecase_fixture(&format!("1912-read-{ignore_case}"), ignore_case);
        let repo = open_at(&root);
        let matcher = IgnoreMatcher::from_repository(&repo).expect("matcher");
        assert_eq!(matcher.ignore_case(), ignore_case);
        let mut flipped = matcher.with_ignore_case(!ignore_case);
        let (flipped_ignored, _) = grit_check(&repo, &mut flipped, None, "build/x.o", false);
        assert_eq!(flipped_ignored, !ignore_case, "with_ignore_case override");
        assert_ignore_check_matches_git(&home, &root);
        assert_status_untracked_matches_git(&home, &root);
        assert_clean_ignored_matches_git(&home, &root);
    }
}

#[test]
fn ignorecase_stage_all_skips_ignored_and_git_agrees() {
    use grit_lib::porcelain::add::{StageMode, StageOptions};
    use grit_lib::progress::NullProgress;
    for ignore_case in [true, false] {
        let (home, root) = ignorecase_fixture(&format!("1912-stage-{ignore_case}"), ignore_case);
        &open_at(&root)
            .index()
            .stage(
                &StageOptions {
                    mode: StageMode::All,
                    ..StageOptions::default()
                },
                &mut NullProgress,
                &grit_lib::progress::CancelToken::never(),
            )
            .expect("stage all");
        let tracked = git_lines(&home, &root, &["ls-files"]);
        assert_eq!(tracked, issue_1912_expected_tracked(ignore_case));
        let git_untracked = git_lines(&home, &root, &["ls-files", "-o", "--exclude-standard"]);
        assert!(git_untracked.is_empty(), "{git_untracked:?}");
    }
}

#[test]
fn ignorecase_auto_stage_commit_skips_ignored_and_fscks() {
    use grit_lib::porcelain::commit::CommitRequest;
    use grit_lib::progress::NullProgress;
    let ident = format!("{AUTHOR} <{EMAIL}> {DATE}");
    for ignore_case in [true, false] {
        let (home, root) = ignorecase_fixture(&format!("1912-commit-{ignore_case}"), ignore_case);
        &open_at(&root)
            .commits()
            .create(
                &grit_lib::commits::CommitOptions::new(
                    &{
                        let mut req = CommitRequest::new("x\n");
                        req.author = Some(ident.parse().expect("signature"));
                        req.committer = Some(ident.parse().expect("signature"));
                        req
                    }
                    .clone(),
                    grit_lib::porcelain::commit::CommitScope::AutoStage,
                ),
                &mut NullProgress,
                &grit_lib::progress::CancelToken::never(),
            )
            .expect("commit");
        let committed = git_lines(&home, &root, &["ls-tree", "-r", "--name-only", "HEAD"]);
        assert_eq!(committed, issue_1912_expected_tracked(ignore_case));
        assert!(hermetic_git(&home, &root, &["fsck", "--strict"])
            .status
            .success());
    }
}

/// Tracked `Foo.log` and `Build/t` renamed on disk to `foo.log` and `build/t`, plus untracked
/// `build/new.o` and `other.log`, under `*.LOG` / `Build/` rules.
fn ignorecase_case_renamed_tracked_fixture(name: &str) -> (PathBuf, PathBuf) {
    let home = unique_tmp("ignore", &format!("{name}-home"));
    let root = unique_tmp("ignore", name);
    fs::create_dir_all(&home).expect("home");
    assert!(hermetic_git(&home, &root, &["init", "-q"]).status.success());
    assert!(
        hermetic_git(&home, &root, &["config", "core.ignorecase", "true"])
            .status
            .success()
    );
    fs::write(root.join(".gitignore"), "*.LOG\nBuild/\n").expect("gitignore");
    fs::create_dir_all(root.join("Build")).expect("Build");
    fs::write(root.join("Foo.log"), "x\n").expect("Foo.log");
    fs::write(root.join("Build/t"), "y\n").expect("Build/t");
    assert!(hermetic_git(
        &home,
        &root,
        &["add", "-f", ".gitignore", "Foo.log", "Build/t"]
    )
    .status
    .success());
    assert!(hermetic_git(&home, &root, &["commit", "-qm", "base"])
        .status
        .success());
    fs::rename(root.join("Foo.log"), root.join("foo.log")).expect("rename file");
    fs::rename(root.join("Build"), root.join("build")).expect("rename dir");
    fs::write(root.join("build/new.o"), "n\n").expect("new.o");
    fs::write(root.join("other.log"), "z\n").expect("other.log");
    (home, root)
}

#[test]
fn ignorecase_case_renamed_tracked_paths_are_not_ignored_like_git() {
    use grit_lib::porcelain::add::{StageMode, StageOptions};
    use grit_lib::porcelain::status::{IgnoredMode, StatusOptions};
    use grit_lib::progress::NullProgress;
    use std::collections::BTreeSet;

    let (home, root) = ignorecase_case_renamed_tracked_fixture("1912-tracked-case");
    let repo = open_at(&root);

    let model = repo
        .status()
        .run(
            &StatusOptions::default().with_ignored(IgnoredMode::Traditional),
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("status");
    let mut git_untracked = BTreeSet::new();
    let mut git_ignored = BTreeSet::new();
    for line in git_lines(&home, &root, &["status", "--porcelain", "--ignored"]) {
        if let Some(p) = line.strip_prefix("?? ") {
            git_untracked.insert(p.to_owned());
        } else if let Some(p) = line.strip_prefix("!! ") {
            git_ignored.insert(p.to_owned());
        }
    }
    let grit_untracked: BTreeSet<String> = model.untracked.into_iter().collect();
    let grit_ignored: BTreeSet<String> = model.ignored.into_iter().collect();
    assert_eq!(grit_untracked, git_untracked, "untracked vs git status");
    assert_eq!(grit_ignored, git_ignored, "ignored vs git status --ignored");
    assert!(!grit_ignored.contains("build/"), "{grit_ignored:?}");

    // `clean --only-ignored` must not remove a directory holding a tracked file.
    assert_clean_ignored_matches_git(&home, &root);

    // `git check-ignore` uses an exact-case tracked check; `ignore_check` matches it.
    let index = repo
        .index()
        .load(&grit_lib::index::IndexLoadOptions::default())
        .expect("index");
    let paths = ["foo.log".to_owned(), "build/t".to_owned()];
    let git_map = git_check_ignore_verbose(&home, &root, &["foo.log", "build/t"], false);
    for check in repo.ignore_check(&paths, &index).expect("ignore_check") {
        assert_match_eq(
            check.path,
            &git_map[&check.path],
            check.ignored,
            &check.matched,
        );
    }

    // Explicitly staging the case-renamed tracked file succeeds, as with git.
    repo.index()
        .stage(
            &StageOptions {
                pathspecs: vec!["foo.log".to_owned()],
                mode: StageMode::All,
                ..StageOptions::default()
            },
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("stage foo.log");
    assert!(hermetic_git(&home, &root, &["add", "--dry-run", "foo.log"])
        .status
        .success());

    // A file under an ignored directory is still refused, naming the directory like git.
    let err = &open_at(&root)
        .index()
        .stage(
            &StageOptions {
                pathspecs: vec!["build/t".to_owned()],
                mode: StageMode::All,
                ..StageOptions::default()
            },
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect_err("build/t is under an ignored directory");
    match err {
        grit_lib::error::Error::Worktree(WorktreeError::PathspecIgnored { paths }) => {
            assert_eq!(paths, ["build"])
        }
        other => panic!("expected PathspecIgnored, got {other:?}"),
    }
    assert!(
        !hermetic_git(&home, &root, &["add", "--dry-run", "build/t"])
            .status
            .success()
    );
    assert!(hermetic_git(&home, &root, &["fsck", "--strict"])
        .status
        .success());
}

/// Issue #2609: a tracked per-directory `.gitignore` removed from the work tree must not keep
/// applying rules unless its index entry is skip-worktree (sparse checkout).
fn issue_2609_deleted_gitignore_fixture(
    name: &str,
    nested: bool,
    staged_only: bool,
) -> (PathBuf, PathBuf) {
    let home = unique_tmp("ignore", &format!("{name}-home"));
    let root = unique_tmp("ignore", name);
    fs::create_dir_all(&home).expect("home");
    assert!(hermetic_git(&home, &root, &["init", "-q"]).status.success());
    if nested {
        fs::create_dir_all(root.join("sub")).expect("sub");
        fs::write(root.join("sub/.gitignore"), "*.o\n").expect("nested gitignore");
        fs::write(root.join("sub/keep.txt"), "k\n").expect("keep");
    } else {
        fs::write(root.join(".gitignore"), "*.o\n").expect("gitignore");
    }
    assert!(
        hermetic_git(&home, &root, &["add", "-A"]).status.success(),
        "git add"
    );
    if !staged_only {
        assert!(
            hermetic_git(&home, &root, &["commit", "-qm", "base"])
                .status
                .success(),
            "git commit"
        );
    }
    if nested {
        fs::remove_file(root.join("sub/.gitignore")).expect("rm sub/.gitignore");
        fs::write(root.join("sub/b.o"), "x\n").expect("b.o");
    } else {
        fs::remove_file(root.join(".gitignore")).expect("rm .gitignore");
        fs::write(root.join("b.o"), "x\n").expect("b.o");
    }
    (home, root)
}

fn assert_path_not_ignored_via_check(home: &Path, root: &Path, repo: &Repository, path: &str) {
    let index = repo
        .index()
        .load(&grit_lib::index::IndexLoadOptions::default())
        .expect("index");
    let checks = repo
        .ignore_check(&[path.to_owned()], &index)
        .expect("ignore_check");
    assert_eq!(checks.len(), 1);
    assert!(!checks[0].ignored, "ignore_check for {path}");
    let git_map = git_check_ignore_verbose(home, root, &[path], false);
    let git = git_map.get(path).expect("git check-ignore");
    assert_match_eq(path, git, checks[0].ignored, &checks[0].matched);
}

fn assert_untracked_lists(home: &Path, root: &Path, paths: &[&str]) {
    use grit_lib::porcelain::status::{StatusOptions, UntrackedMode};
    use grit_lib::progress::{CancelToken, NullProgress};

    let repo = open_at(root);
    let model = repo
        .status()
        .run(
            &StatusOptions::default().with_untracked(UntrackedMode::All),
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("status");
    let grit: std::collections::BTreeSet<String> = model.untracked.into_iter().collect();
    let git_untracked: std::collections::BTreeSet<String> =
        git_lines(home, root, &["status", "--porcelain", "-unormal"])
            .iter()
            .filter_map(|l| l.strip_prefix("?? ").map(str::to_owned))
            .collect();
    for path in paths {
        assert!(
            grit.contains(path),
            "grit status should list {path} untracked; got {grit:?}"
        );
        assert!(
            git_untracked.contains(path),
            "git status should list {path} untracked; got {git_untracked:?}"
        );
    }
    assert_eq!(grit, git_untracked, "untracked set vs git");
}

#[test]
fn issue_2609_deleted_tracked_gitignore_lists_formerly_ignored_untracked() {
    let (home, root) = issue_2609_deleted_gitignore_fixture("2609-root", false, false);
    let repo = open_at(&root);
    assert_path_not_ignored_via_check(&home, &root, &repo, "b.o");
    assert_untracked_lists(&home, &root, &["b.o"]);
}

#[test]
fn issue_2609_deleted_nested_gitignore_lists_formerly_ignored_untracked() {
    let (home, root) = issue_2609_deleted_gitignore_fixture("2609-nested", true, false);
    let repo = open_at(&root);
    assert_path_not_ignored_via_check(&home, &root, &repo, "sub/b.o");
    assert_untracked_lists(&home, &root, &["sub/b.o"]);
}

#[test]
fn issue_2609_deleted_staged_only_gitignore_lists_formerly_ignored_untracked() {
    let (home, root) = issue_2609_deleted_gitignore_fixture("2609-staged", false, true);
    let repo = open_at(&root);
    assert_path_not_ignored_via_check(&home, &root, &repo, "b.o");
    assert_untracked_lists(&home, &root, &["b.o"]);
}

#[test]
fn issue_2609_skip_worktree_deleted_gitignore_still_ignores_like_git() {
    let (home, root) = issue_2609_deleted_gitignore_fixture("2609-skip-wt", false, false);
    assert!(hermetic_git(
        &home,
        &root,
        &["update-index", "--skip-worktree", ".gitignore"]
    )
    .status
    .success());
    let repo = open_at(&root);
    let index = repo
        .index()
        .load(&grit_lib::index::IndexLoadOptions::default())
        .expect("index");
    let entry = index.get(b".gitignore", 0).expect("stage-0 .gitignore");
    assert!(entry.skip_worktree());
    let checks = repo
        .ignore_check(&["b.o".to_owned()], &index)
        .expect("ignore_check");
    assert!(checks[0].ignored, "skip-worktree gitignore still applies");
    let git_map = git_check_ignore_verbose(&home, &root, &["b.o"], false);
    assert_match_eq("b.o", git_map.get("b.o").unwrap(), true, &checks[0].matched);
    use grit_lib::porcelain::status::{StatusOptions, UntrackedMode};
    use grit_lib::progress::{CancelToken, NullProgress};
    let model = repo
        .status()
        .run(
            &StatusOptions::default().with_untracked(UntrackedMode::All),
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("status");
    assert!(
        !model.untracked.iter().any(|p| p == "b.o"),
        "b.o should stay ignored: {:?}",
        model.untracked
    );
}

#[test]
fn issue_2609_assume_unchanged_deleted_gitignore_does_not_ignore_like_git() {
    let (home, root) = issue_2609_deleted_gitignore_fixture("2609-assume", false, false);
    assert!(hermetic_git(
        &home,
        &root,
        &["update-index", "--assume-unchanged", ".gitignore"]
    )
    .status
    .success());
    let repo = open_at(&root);
    assert_path_not_ignored_via_check(&home, &root, &repo, "b.o");
    assert_untracked_lists(&home, &root, &["b.o"]);
}

#[test]
fn issue_2609_sparse_skip_gitignore_missing_on_disk_still_ignores_like_git() {
    let home = unique_tmp("ignore", "2609-sparse-home");
    let root = unique_tmp("ignore", "2609-sparse");
    fs::create_dir_all(&home).expect("home");
    assert!(hermetic_git(&home, &root, &["init", "-q"]).status.success());
    fs::create_dir_all(root.join("skip")).expect("skip");
    fs::write(root.join("skip/.gitignore"), "*.o\n").expect("skip gitignore");
    fs::write(root.join("skip/b.o"), "x\n").expect("tracked o");
    fs::write(root.join("keep.txt"), "k\n").expect("keep");
    assert!(
        hermetic_git(&home, &root, &["add", "-A"]).status.success(),
        "git add"
    );
    assert!(
        hermetic_git(&home, &root, &["commit", "-qm", "base"])
            .status
            .success(),
        "git commit"
    );
    assert!(
        hermetic_git(&home, &root, &["sparse-checkout", "init", "--cone"])
            .status
            .success()
    );
    assert!(
        hermetic_git(&home, &root, &["sparse-checkout", "set", "keep.txt"])
            .status
            .success(),
        "sparse set"
    );
    assert!(
        !root.join("skip/.gitignore").exists(),
        "sparse checkout must drop skip/.gitignore from work tree"
    );
    fs::write(root.join("skip/c.o"), "y\n").expect("new o under skip");

    let repo = open_at(&root);
    let index = repo
        .index()
        .load(&grit_lib::index::IndexLoadOptions::default())
        .expect("index");
    let gitignore = index
        .get(b"skip/.gitignore", 0)
        .expect("skip/.gitignore in index");
    assert!(
        gitignore.skip_worktree(),
        "sparse-excluded .gitignore should be skip-worktree"
    );
    let checks = repo
        .ignore_check(&["skip/c.o".to_owned()], &index)
        .expect("ignore_check");
    assert!(
        checks[0].ignored,
        "skip/c.o should match sparse skip/.gitignore"
    );
    let git_map = git_check_ignore_verbose(&home, &root, &["skip/c.o"], false);
    assert_match_eq(
        "skip/c.o",
        git_map.get("skip/c.o").unwrap(),
        true,
        &checks[0].matched,
    );
}

#[test]
fn issue_2609_add_does_not_treat_b_o_as_ignored_after_gitignore_deleted() {
    use grit_lib::porcelain::add::{StageMode, StageOptions};
    use grit_lib::progress::{CancelToken, NullProgress};

    let (home, root) = issue_2609_deleted_gitignore_fixture("2609-add", false, false);
    let repo = open_at(&root);
    assert!(
        hermetic_git(&home, &root, &["add", "--dry-run", "b.o"])
            .status
            .success(),
        "git add --dry-run b.o must succeed"
    );
    repo.index()
        .stage(
            &StageOptions {
                pathspecs: vec!["b.o".to_owned()],
                mode: StageMode::All,
                ..StageOptions::default()
            },
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("stage b.o after deleted .gitignore");
}

#[test]
fn issue_2609_untracked_cache_status_after_git_written_untr() {
    use grit_lib::index::IndexLoadOptions;
    use grit_lib::porcelain::status::{StatusOptions, UntrackedMode};
    use grit_lib::progress::{CancelToken, NullProgress};

    let (home, root) = issue_2609_deleted_gitignore_fixture("2609-untr", false, false);
    assert!(
        hermetic_git(&home, &root, &["config", "core.untrackedCache", "true"])
            .status
            .success()
    );
    assert!(
        hermetic_git(&home, &root, &["update-index", "--untracked-cache"])
            .status
            .success(),
        "git writes UNTR extension"
    );
    let repo = open_at(&root);
    let index = repo
        .index()
        .load(&IndexLoadOptions::default())
        .expect("index");
    assert!(
        index.untracked_cache.is_some(),
        "index should carry git-written UNTR"
    );
    assert_untracked_lists(&home, &root, &["b.o"]);
    let model = repo
        .status()
        .run(
            &StatusOptions::default().with_untracked(UntrackedMode::All),
            &mut NullProgress,
            &CancelToken::never(),
        )
        .expect("status with untracked cache");
    assert!(
        model.untracked.iter().any(|p| p == "b.o"),
        "UNTR-backed status must list b.o: {:?}",
        model.untracked
    );
}
