//! Exclusion-filter integration tests.
//!
//! Negated `extra` excludes can never re-include a path the built-in set
//! excludes, whichever layer supplies them, and among themselves follow
//! Git's exclude semantics: a negation cannot re-include a path below an
//! excluded directory.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use tempfile::TempDir;

mod support;

use support::waft;

fn git(dir: &Path, args: &[&str]) -> String {
    let output = support::git_command()
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn make_repo() -> TempDir {
    let dir = TempDir::new().unwrap();
    git(dir.path(), &["init"]);
    git(dir.path(), &["config", "user.email", "test@test.com"]);
    git(dir.path(), &["config", "user.name", "Test"]);
    dir
}

fn write_file(dir: &Path, rel_path: &str, content: &str) {
    let path = dir.join(rel_path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&path, content).unwrap();
}

/// Run `waft list` from `source` (so project configs are discovered) under
/// both Git backends, with `envs` set, and return the agreed listing.
fn list_with_env(source: &Path, args: &[&str], envs: &[(&str, &str)]) -> BTreeSet<String> {
    let outputs: Vec<BTreeSet<String>> = ["gix", "cli"]
        .into_iter()
        .map(|backend| {
            let mut cmd = waft();
            cmd.env("WAFT_GIT_BACKEND", backend)
                .current_dir(source)
                .args(["list", "--source"])
                .arg(source)
                .args(args);
            for (key, value) in envs {
                cmd.env(key, value);
            }
            let assert = cmd.assert().success();
            String::from_utf8(assert.get_output().stdout.clone())
                .unwrap()
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect()
        })
        .collect();
    assert_eq!(outputs[0], outputs[1], "gix and cli backend results differ");
    outputs[0].clone()
}

fn list(source: &Path, args: &[&str]) -> BTreeSet<String> {
    list_with_env(source, args, &[])
}

fn set(paths: &[&str]) -> BTreeSet<String> {
    paths.iter().map(|p| p.to_string()).collect()
}

/// The reported fixture: tool state and a secret, all ignored and selected
/// by `.worktreeinclude`.
fn setup_tool_state() -> TempDir {
    let repo = make_repo();
    let rules = ".claude/\n.conductor/\n.env\n";
    write_file(repo.path(), ".gitignore", rules);
    write_file(repo.path(), ".worktreeinclude", rules);
    git(repo.path(), &["add", ".gitignore", ".worktreeinclude"]);
    git(repo.path(), &["commit", "-m", "init"]);
    write_file(repo.path(), ".claude/settings.json", "{}\n");
    write_file(repo.path(), ".conductor/dev.key", "key\n");
    write_file(repo.path(), ".env", "SECRET=1\n");
    repo
}

fn commit_project_config(repo: &Path, toml: &str) {
    write_file(repo, ".waft.toml", toml);
    git(repo, &["add", ".waft.toml"]);
    git(repo, &["commit", "-m", "add project config"]);
}

#[test]
fn negated_cli_extras_cannot_reinclude_builtin_exclusions() {
    let repo = setup_tool_state();
    let builtin = ["--builtin-exclude-set", "tooling-v1"];
    assert_eq!(list(repo.path(), &builtin), set(&[".env"]));

    let negations: &[&[&str]] = &[
        &["!.claude/settings.json"],
        &["!*"],
        &["!**"],
        &["!.claude/", "!.conductor/"],
        &["!.claude/**", "!.conductor/**"],
    ];
    for negation in negations {
        let mut args = builtin.to_vec();
        for pattern in *negation {
            args.extend(["--extra-exclude", pattern]);
        }
        assert_eq!(list(repo.path(), &args), set(&[".env"]), "{negation:?}");

        // The `wt` profile selects `tooling-v1` itself.
        let mut args = vec!["--compat-profile", "wt"];
        for pattern in *negation {
            args.extend(["--extra-exclude", pattern]);
        }
        assert_eq!(list(repo.path(), &args), set(&[".env"]), "wt {negation:?}");
    }

    // The same through the environment layer.
    assert_eq!(
        list_with_env(
            repo.path(),
            &builtin,
            &[("WAFT_EXTRA_EXCLUDE", "!*,!.claude/settings.json")]
        ),
        set(&[".env"])
    );
}

#[test]
fn negated_project_config_extras_cannot_reinclude_builtin_exclusions() {
    let repo = setup_tool_state();
    commit_project_config(repo.path(), "version = 1\n[exclude]\nextra = [\"!*\"]\n");

    let builtin = ["--builtin-exclude-set", "tooling-v1"];
    assert_eq!(list(repo.path(), &builtin), set(&[".env"]));

    for backend in ["gix", "cli"] {
        let assert = waft()
            .env("WAFT_GIT_BACKEND", backend)
            .current_dir(repo.path())
            .args(builtin)
            .args(["-v", "info", ".claude/settings.json"])
            .assert()
            .success();
        let stdout = String::from_utf8(assert.get_output().stdout.clone()).unwrap();
        assert!(
            stdout.contains("    - !*"),
            "the project extra is in effect: {stdout}"
        );
        assert!(
            stdout.contains("eligible_to_copy: no"),
            "{backend}: {stdout}"
        );
    }

    // A project config that selects the set itself cannot negate it either.
    commit_project_config(
        repo.path(),
        "version = 1\n[exclude]\nbuiltin_set = \"tooling-v1\"\n\
         extra = [\"!.claude/settings.json\", \"!.conductor/\"]\n",
    );
    assert_eq!(list(repo.path(), &[]), set(&[".env"]));
}

#[test]
fn copy_withholds_builtin_exclusions_despite_negated_project_extras() {
    let repo = setup_tool_state();
    commit_project_config(repo.path(), "version = 1\n[exclude]\nextra = [\"!*\"]\n");
    let worktrees = TempDir::new().unwrap();
    let linked = worktrees.path().join("linked");
    git(
        repo.path(),
        &["worktree", "add", linked.to_str().unwrap(), "-b", "linked"],
    );

    waft()
        .current_dir(repo.path())
        .args(["--builtin-exclude-set", "tooling-v1", "copy", "--dest"])
        .arg(&linked)
        .assert()
        .success();

    assert!(linked.join(".env").is_file());
    assert!(!linked.join(".claude/settings.json").exists());
    assert!(!linked.join(".conductor/dev.key").exists());
}

#[test]
fn lower_precedence_negation_cannot_reinclude_below_a_cli_excluded_directory() {
    let repo = make_repo();
    write_file(repo.path(), ".gitignore", "secrets/\n*.pem\n");
    write_file(repo.path(), ".worktreeinclude", "secrets/\n*.pem\n");
    git(repo.path(), &["add", ".gitignore", ".worktreeinclude"]);
    git(repo.path(), &["commit", "-m", "init"]);
    write_file(repo.path(), "secrets/key", "key\n");
    write_file(repo.path(), "public.pem", "pem\n");
    commit_project_config(
        repo.path(),
        "version = 1\n[exclude]\nextra = [\"!secrets/key\", \"!public.pem\"]\n",
    );

    assert_eq!(list(repo.path(), &[]), set(&["public.pem", "secrets/key"]));
    assert_eq!(
        list(
            repo.path(),
            &["--extra-exclude", "secrets/", "--extra-exclude", "*.pem"]
        ),
        set(&[])
    );
}

/// Extras on their own exclude exactly what Git excludes with the same
/// lines in an exclude file (`git ls-files -o -i --exclude-from`).
#[test]
fn extras_follow_git_exclude_semantics() {
    let repo = make_repo();
    write_file(repo.path(), ".gitignore", "*\n!.gitignore\n");
    git(repo.path(), &["add", ".gitignore"]);
    git(repo.path(), &["commit", "-m", "init"]);
    for path in [
        "a.log",
        "keep.log",
        "keep",
        "sub/keep.log",
        "sub/b.log",
        "logs/keep.md",
        "logs/a.log",
        "logs/sub/keep.md",
        "x/keep",
        "secrets/key",
        "a.pem",
        "d/b.pem",
        "top.txt",
        "src/main.rs",
        "lib/src.rs",
        "deep/a/b/c.txt",
    ] {
        write_file(repo.path(), path, "x\n");
    }
    let everything = set(
        &git(repo.path(), &["ls-files", "-o", "-i", "--exclude-standard"])
            .lines()
            .collect::<Vec<_>>(),
    );
    assert_eq!(everything.len(), 16);

    let pattern_sets: &[&[&str]] = &[
        &["*.log", "!keep.log"],
        &["*.log", "!keep.log", "sub/*.log"],
        &["logs/", "!logs/keep.md"],
        &["logs/*", "!logs/keep.md", "!logs/sub/keep.md"],
        &["*", "!keep"],
        &["*", "!*/"],
        &["*", "!*/", "!keep*"],
        &["/"],
        &["*/"],
        &["**/"],
        &["secrets/", "!secrets/key"],
        &["src"],
        &["/top.txt"],
        &["deep/**", "!deep/a/"],
        &["deep/", "!deep/**"],
        &["deep/a", "!deep/a/b/c.txt"],
        &["deep/**/c.txt", "!**/b/"],
        &["*.pem", "!a.pem"],
        &["d", "!d/b.pem"],
        &["!*", "*.txt"],
    ];
    let exclude_file = TempDir::new().unwrap();
    let exclude_path = exclude_file.path().join("exclude");
    for patterns in pattern_sets {
        fs::write(&exclude_path, patterns.join("\n") + "\n").unwrap();
        let git_excluded = set(&git(
            repo.path(),
            &[
                "ls-files",
                "-o",
                "-i",
                "--exclude-from",
                exclude_path.to_str().unwrap(),
            ],
        )
        .lines()
        .collect::<Vec<_>>());
        let expected: BTreeSet<String> = everything.difference(&git_excluded).cloned().collect();

        let mut args = vec![
            "--when-missing-worktreeinclude",
            "all-ignored",
            "--builtin-exclude-set",
            "none",
        ];
        for pattern in *patterns {
            args.extend(["--extra-exclude", pattern]);
        }
        assert_eq!(list(repo.path(), &args), expected, "extras {patterns:?}");
    }
}
