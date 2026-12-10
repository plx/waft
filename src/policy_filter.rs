//! Post-selection exclusion filter driven by [`ResolvedPolicy`].
//!
//! Selection (worktreeinclude or all-ignored) produces a candidate set; this
//! module drops paths that the active policy says should never be copied.
//! Two contributing knobs:
//!
//! - `policy.builtin_exclude_set`: a curated, named pattern set that ships
//!   with waft. Currently `tooling-v1` is the only non-empty set; it covers
//!   well-known tool-state directories (`.conductor/`, `.claude/`,
//!   `.worktrees/`, common VCS dirs, etc.) so worktrunk-equivalent behavior
//!   can be obtained without users hand-curating a list.
//! - `policy.extra_excludes`: arbitrary user-supplied gitignore-style
//!   patterns that layer on top of the builtin set.
//!
//! # Exclusion semantics
//!
//! The built-in set and the extras compile to two *separate* gitignore
//! matchers. Each matcher is asked about the candidate and then about each of
//! its parent directories, never about the source root itself. At one level,
//! the last pattern of a matcher that matches decides, as within a
//! `.gitignore`. The candidate is dropped when either matcher selects any
//! level with a non-negated pattern. Consequently:
//!
//! - A negated extra (`!pattern`) only overrides earlier extras that match
//!   the same path or directory. It never re-includes a path below an
//!   excluded directory, matching Git, which does not descend into an
//!   excluded directory.
//! - No extra can re-include a path the built-in set excludes: the built-in
//!   matcher never sees an extra.
//! - Extras append in precedence order (user config, project configs,
//!   environment, CLI), so a negation from a lower-precedence layer, such as
//!   a committed `.waft.toml`, cannot override a pattern from a
//!   higher-precedence layer, such as `--extra-exclude`.
//!
//! The filter narrows the selection candidate set; Git ignore/tracked
//! membership is still checked by the command's canonical eligibility pass.

use std::path::Path;

use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use waft_verified::exclusion::{self, LevelMatchOracle, LevelVerdicts};
use waft_verified::rules::precedence::MatchKind;

use crate::config::{BuiltinExcludeSet, ResolvedPolicy};
use crate::error::{Error, Result};
use crate::path::RepoRelPath;

/// Gitignore-style patterns shipped with the `tooling-v1` set.
///
/// Each pattern is interpreted as if it were a line in a `.gitignore` at
/// `source_root`. Directory patterns (trailing `/`) match anything under
/// that directory; explicit children would also work but the directory
/// form is shorter and matches the matrix doc's listing. None is negated,
/// and extras cannot negate them (see the module documentation).
pub const TOOLING_V1_PATTERNS: &[&str] = &[
    ".conductor/",
    ".claude/",
    ".worktrees/",
    ".git/",
    ".jj/",
    ".hg/",
    ".svn/",
    ".bzr/",
    ".pijul/",
    ".sl/",
    ".entire/",
    ".pi/",
];

/// The root the exclusion matchers are built with.
///
/// `ignore` strips its matcher root from a candidate before matching it.
/// Candidates here are repository-relative paths (and their parents), which
/// never begin with `/`, so under this root nothing is stripped and every
/// pattern is matched against the repository-relative path exactly, however
/// the caller spells `source_root`.
const MATCHER_ROOT: &str = "/";

/// Whether exclusion matching must be conservative about case aliases.
///
/// A repository may explicitly set `core.ignoreCase=false` even though its
/// macOS or Windows worktree still aliases differently-cased names. Built-in
/// safety exclusions must follow the filesystem threat model, not trust that
/// configuration bit alone.
///
/// This is intentionally *not* [`crate::git::case_folding_applies`], which
/// decides whether two repository paths are the same path. The two answers
/// can differ — on a case-sensitive volume configured `core.ignoreCase=false`,
/// `Vendor/` is genuinely not the `vendor/` submodule, yet a `vendor/**`
/// exclusion still withholds it — because the failure modes are not
/// symmetric. Treating two distinct paths as one *drops a legitimate
/// candidate*, so path comparison must be exact; failing to exclude a file
/// *copies a secret*, so exclusion takes `core_ignore_case` as a lower bound
/// and stays conservative where the platform may alias names.
pub fn effective_case_insensitive(core_ignore_case: bool) -> bool {
    exclusion::exclusion_folds_case(core_ignore_case, cfg!(any(target_os = "macos", windows)))
}

/// The compiled exclusion policy: the built-in set and the extras, each in
/// its own matcher so that no extra can negate a built-in pattern.
#[derive(Clone, Debug)]
pub struct Excluder {
    builtin: Option<Gitignore>,
    extras: Option<Gitignore>,
}

impl Excluder {
    /// Whether the policy excludes `rel`.
    ///
    /// `is_dir` says whether `rel` itself is a directory; its parents always
    /// are. `rel` is excluded when, at `rel` or at any parent directory below
    /// the source root, the built-in matcher or the extras matcher decides
    /// with a non-negated pattern. The walk and the decision are the verified
    /// `exclusion::path_excluded` kernel; [`ExclusionLevels`] supplies the
    /// matchers' answers.
    pub fn excludes(&self, rel: &RepoRelPath, is_dir: bool) -> bool {
        let mut levels = ExclusionLevels::new(self, Path::new(rel.as_str()), is_dir);
        exclusion::path_excluded(&mut levels)
    }
}

/// The exclusion matchers' answers for one candidate, level by level: the
/// path itself, then each parent directory, without the empty path (the
/// source root, which a pattern such as `*` or `*/` would otherwise match).
///
/// Each level is asked of the built-in matcher and the extras matcher with
/// `Gitignore::matched`. Both are rooted at [`MATCHER_ROOT`], which no level
/// of a repository-relative path begins with, so `ignore` matches every
/// level exactly as given.
struct ExclusionLevels<'a> {
    excluder: &'a Excluder,
    levels: Vec<&'a Path>,
    is_dir: bool,
}

impl<'a> ExclusionLevels<'a> {
    fn new(excluder: &'a Excluder, path: &'a Path, is_dir: bool) -> Self {
        let levels = path
            .ancestors()
            .take_while(|level| !level.as_os_str().is_empty())
            .collect();
        ExclusionLevels {
            excluder,
            levels,
            is_dir,
        }
    }
}

impl LevelMatchOracle for ExclusionLevels<'_> {
    fn levels(&self) -> usize {
        self.levels.len()
    }

    fn query_level(&mut self, l: usize) -> LevelVerdicts {
        // Only the path itself may be a file; every parent is a directory.
        let is_dir = if l == 0 { self.is_dir } else { true };
        let level = self.levels[l];
        LevelVerdicts {
            builtin: verdict(self.excluder.builtin.as_ref(), level, is_dir),
            extra: verdict(self.excluder.extras.as_ref(), level, is_dir),
        }
    }
}

/// `matcher`'s verdict for `level` alone, `None` without a matcher.
fn verdict(matcher: Option<&Gitignore>, level: &Path, is_dir: bool) -> Option<MatchKind> {
    match matcher?.matched(level, is_dir) {
        Match::None => None,
        Match::Ignore(_) => Some(MatchKind::Ignore),
        Match::Whitelist(_) => Some(MatchKind::Whitelist),
    }
}

/// Build the exclusion matchers implied by the active policy.
///
/// Returns `Ok(None)` when neither the builtin set nor `extra_excludes`
/// contribute any pattern, i.e. nothing would ever be filtered.
pub fn build_excluder(policy: &ResolvedPolicy) -> Result<Option<Excluder>> {
    build_excluder_with_case(policy, false)
}

/// Build the exclusion matchers, honoring the repository's
/// `core.ignoreCase` setting.
pub fn build_excluder_with_case(
    policy: &ResolvedPolicy,
    case_insensitive: bool,
) -> Result<Option<Excluder>> {
    let builtin_patterns = match policy.builtin_exclude_set {
        BuiltinExcludeSet::None => &[][..],
        BuiltinExcludeSet::ToolingV1 => TOOLING_V1_PATTERNS,
    };
    let builtin = compile(
        builtin_patterns.iter().copied(),
        "builtin",
        case_insensitive,
    )?;
    let extras = compile(
        policy.extra_excludes.iter().map(String::as_str),
        "extra",
        case_insensitive,
    )?;
    if builtin.is_none() && extras.is_none() {
        return Ok(None);
    }
    Ok(Some(Excluder { builtin, extras }))
}

/// Compile one group of patterns into its own matcher, or `None` when the
/// group is empty.
fn compile<'a>(
    patterns: impl IntoIterator<Item = &'a str>,
    group: &str,
    case_insensitive: bool,
) -> Result<Option<Gitignore>> {
    let mut builder = GitignoreBuilder::new(MATCHER_ROOT);
    if case_insensitive {
        builder.case_insensitive(true).map_err(|e| Error::Config {
            message: format!("failed to enable case-insensitive excludes: {e}"),
        })?;
    }
    let mut any = false;
    for pat in patterns {
        builder.add_line(None, pat).map_err(|e| Error::Config {
            message: format!("invalid {group} exclude pattern {pat:?}: {e}"),
        })?;
        any = true;
    }
    if !any {
        return Ok(None);
    }
    let matcher = builder.build().map_err(|e| Error::Config {
        message: format!("failed to compile {group} exclude patterns: {e}"),
    })?;
    Ok(Some(matcher))
}

/// Apply the policy-driven exclusion filter to `candidates`.
///
/// Mutates in place by retaining only entries the policy does not exclude
/// (see the module documentation), including ancestor directory matches —
/// e.g. a candidate `foo/bar.txt` is dropped when the policy includes
/// `foo/`.
pub fn filter_paths(
    candidates: &mut Vec<RepoRelPath>,
    policy: &ResolvedPolicy,
    source_root: &Path,
) -> Result<()> {
    filter_paths_with_case(candidates, policy, source_root, false)
}

/// Apply exclusions using the repository's effective case-sensitivity.
///
/// `source_root` is only used to ask whether a candidate is a directory;
/// patterns always match the repository-relative path.
pub fn filter_paths_with_case(
    candidates: &mut Vec<RepoRelPath>,
    policy: &ResolvedPolicy,
    source_root: &Path,
    case_insensitive: bool,
) -> Result<()> {
    let excluder = match build_excluder_with_case(policy, case_insensitive)? {
        Some(excluder) => excluder,
        None => return Ok(()),
    };
    candidates.retain(|rel| !excluder.excludes(rel, rel.to_path(source_root).is_dir()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BuiltinExcludeSet, CompatProfile, ConfigLayer, ResolvedPolicy};

    fn rel(s: &str) -> RepoRelPath {
        RepoRelPath::from_normalized(s.to_string())
    }

    fn policy_with(profile: Option<CompatProfile>, builtin: BuiltinExcludeSet) -> ResolvedPolicy {
        let mut layer = ConfigLayer {
            builtin_exclude_set: Some(builtin),
            ..ConfigLayer::default()
        };
        if let Some(p) = profile {
            layer.profile = Some(p);
        }
        ResolvedPolicy::from_layers([&layer])
    }

    fn kept(policy: &ResolvedPolicy, paths: &[&str]) -> Vec<String> {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut candidates: Vec<_> = paths.iter().map(|p| rel(p)).collect();
        filter_paths(&mut candidates, policy, tmp.path()).unwrap();
        candidates.iter().map(|p| p.as_str().to_string()).collect()
    }

    fn extras(patterns: &[&str]) -> ResolvedPolicy {
        let mut policy = ResolvedPolicy::default();
        policy
            .extra_excludes
            .extend(patterns.iter().map(|p| p.to_string()));
        policy
    }

    #[test]
    fn no_builtin_no_extras_yields_no_matcher() {
        let policy = ResolvedPolicy::default();
        assert!(build_excluder(&policy).unwrap().is_none());
    }

    #[test]
    fn builtin_patterns_are_not_negated() {
        assert!(TOOLING_V1_PATTERNS.iter().all(|p| !p.starts_with('!')));
    }

    #[test]
    fn negated_extras_cannot_reinclude_builtin_exclusions() {
        let guarded = [
            ".claude/settings.json",
            ".claude/nested/state.json",
            ".conductor/dev.key",
            ".git/config",
            "sub/.worktrees/wt/.env",
        ];
        let negations: &[&[&str]] = &[
            &["!.claude/settings.json"],
            &["!*"],
            &["!**"],
            &["!.claude/", "!.claude/**"],
            &["!/.claude", "!.claude/*", "!.claude/nested/"],
            &["!.conductor/", "!.git/", "!.worktrees/", "!sub/"],
            &["*.json", "!*.json", "!*.key", "!config", "!.env"],
        ];
        for negation in negations {
            let mut policy = policy_with(None, BuiltinExcludeSet::ToolingV1);
            policy
                .extra_excludes
                .extend(negation.iter().map(|p| p.to_string()));
            let mut paths = guarded.to_vec();
            paths.push(".env");
            assert_eq!(kept(&policy, &paths), vec![".env"], "extras {negation:?}");
        }
    }

    #[test]
    fn negated_extra_overrides_earlier_extras_at_the_same_level() {
        let policy = extras(&["*.log", "!keep.log"]);
        assert_eq!(
            kept(&policy, &["a.log", "keep.log", "sub/keep.log", "sub/b.log"]),
            vec!["keep.log", "sub/keep.log"]
        );
        // Last match wins at one level, so a later positive pattern
        // re-excludes what an earlier negation kept.
        let policy = extras(&["*.log", "!keep.log", "sub/*.log"]);
        assert_eq!(
            kept(&policy, &["keep.log", "sub/keep.log"]),
            vec!["keep.log"]
        );
    }

    #[test]
    fn negated_extra_cannot_reinclude_below_an_excluded_directory() {
        // Git does not descend into an excluded directory, so `logs/`
        // followed by `!logs/keep.md` keeps nothing below `logs`.
        let policy = extras(&["logs/", "!logs/keep.md"]);
        assert_eq!(
            kept(&policy, &["logs/keep.md", "logs/a.log", "notes.md"]),
            vec!["notes.md"]
        );
        // Excluding the directory's entries instead lets a negation keep
        // a direct child, but not a file in an excluded subdirectory.
        let policy = extras(&["logs/*", "!logs/keep.md", "!logs/sub/keep.md"]);
        assert_eq!(
            kept(&policy, &["logs/keep.md", "logs/a.log", "logs/sub/keep.md"]),
            vec!["logs/keep.md"]
        );
        // `*` matches every level, so `!keep` only keeps a root-level
        // `keep`: the directory `x` of `x/keep` is excluded.
        let policy = extras(&["*", "!keep"]);
        assert_eq!(kept(&policy, &["keep", "x/keep", "other"]), vec!["keep"]);
    }

    #[test]
    fn source_root_itself_is_never_matched() {
        // `ignore` matches the empty path with `/`, `*/` and `**/`; asking
        // about the source root would exclude every root-level file.
        for pattern in ["/", "*/", "**/"] {
            let policy = extras(&[pattern]);
            let expected: &[&str] = if pattern == "/" {
                &["a", "d/a"]
            } else {
                &["a"]
            };
            assert_eq!(
                kept(&policy, &["a", "d/a"]),
                expected,
                "pattern {pattern:?}"
            );
        }
    }

    #[test]
    fn lower_precedence_negation_cannot_override_higher_precedence_extra() {
        // A committed project config (lower precedence) cannot negate the
        // patterns of a CLI flag or environment variable (higher), at the
        // same level or below an excluded directory.
        let project = ConfigLayer {
            extra_excludes: vec!["!secrets/key".into(), "!*.pem".into(), "!*".into()],
            ..ConfigLayer::default()
        };
        let cli = ConfigLayer {
            extra_excludes: vec!["secrets/".into(), "*.pem".into()],
            ..ConfigLayer::default()
        };
        let policy = ResolvedPolicy::from_layers([&project, &cli]);
        assert_eq!(
            kept(&policy, &["secrets/key", "a.pem", "d/b.pem", "notes.md"]),
            vec!["notes.md"]
        );
        // A higher-precedence negation still overrides a lower-precedence
        // pattern matching the same path, as `replace_extra` could.
        let user = ConfigLayer {
            extra_excludes: vec!["*.pem".into()],
            ..ConfigLayer::default()
        };
        let project = ConfigLayer {
            extra_excludes: vec!["!public.pem".into()],
            ..ConfigLayer::default()
        };
        let policy = ResolvedPolicy::from_layers([&user, &project]);
        assert_eq!(
            kept(&policy, &["public.pem", "private.pem"]),
            vec!["public.pem"]
        );
    }

    #[test]
    fn patterns_match_the_repo_relative_path_whatever_the_source_root() {
        // `ignore` would strip a relative matcher root such as `src` from
        // the candidate `src/main.rs`; the matchers are rooted so that
        // nothing is stripped.
        let policy = extras(&["src", "/top.txt"]);
        let tmp = tempfile::TempDir::new().unwrap();
        for root in [tmp.path(), Path::new("src"), Path::new("."), Path::new("")] {
            let mut candidates = vec![rel("src/main.rs"), rel("top.txt"), rel("src/top.txt")];
            filter_paths(&mut candidates, &policy, root).unwrap();
            assert_eq!(candidates, Vec::<RepoRelPath>::new(), "root {root:?}");
            let mut candidates = vec![rel("lib/src.rs"), rel("lib/top.txt")];
            filter_paths(&mut candidates, &policy, root).unwrap();
            assert_eq!(
                candidates,
                vec![rel("lib/src.rs"), rel("lib/top.txt")],
                "root {root:?}"
            );
        }
    }

    #[test]
    fn directory_candidate_matches_directory_only_patterns() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("build")).unwrap();
        std::fs::write(tmp.path().join("dist"), "").unwrap();
        let policy = extras(&["build/", "dist/"]);
        let mut candidates = vec![rel("build"), rel("dist")];
        filter_paths(&mut candidates, &policy, tmp.path()).unwrap();
        assert_eq!(candidates, vec![rel("dist")]);
    }

    #[test]
    fn tooling_v1_drops_conductor_subtree() {
        let policy = policy_with(None, BuiltinExcludeSet::ToolingV1);
        let tmp = tempfile::TempDir::new().unwrap();
        let mut candidates = vec![
            rel(".conductor/state/dev.key"),
            rel(".env"),
            rel("src/main.rs"),
        ];
        filter_paths(&mut candidates, &policy, tmp.path()).unwrap();
        let names: Vec<_> = candidates.iter().map(|p| p.as_str()).collect();
        assert!(!names.contains(&".conductor/state/dev.key"));
        assert!(names.contains(&".env"));
        assert!(names.contains(&"src/main.rs"));
    }

    #[test]
    fn extra_excludes_apply_on_top_of_builtin() {
        let mut policy = policy_with(None, BuiltinExcludeSet::ToolingV1);
        policy.extra_excludes.push("**/*.tmp".to_string());
        let tmp = tempfile::TempDir::new().unwrap();
        let mut candidates = vec![rel(".conductor/x.key"), rel("foo/bar.tmp"), rel("keep.me")];
        filter_paths(&mut candidates, &policy, tmp.path()).unwrap();
        let names: Vec<_> = candidates.iter().map(|p| p.as_str()).collect();
        assert_eq!(names, vec!["keep.me"]);
    }

    #[test]
    fn extras_only_no_builtin_still_filters() {
        let mut policy = ResolvedPolicy::default();
        policy.extra_excludes.push("logs/".to_string());
        let tmp = tempfile::TempDir::new().unwrap();
        let mut candidates = vec![rel("logs/today.log"), rel("notes.md")];
        filter_paths(&mut candidates, &policy, tmp.path()).unwrap();
        let names: Vec<_> = candidates.iter().map(|p| p.as_str()).collect();
        assert_eq!(names, vec!["notes.md"]);
    }

    #[test]
    fn invalid_extra_pattern_returns_error() {
        let mut policy = ResolvedPolicy::default();
        // Trailing backslash is malformed.
        policy.extra_excludes.push("\\".to_string());
        let tmp = tempfile::TempDir::new().unwrap();
        let mut candidates = vec![rel("a")];
        let err = filter_paths(&mut candidates, &policy, tmp.path()).unwrap_err();
        assert!(err.to_string().contains("exclude pattern"));
    }

    #[test]
    fn tooling_excludes_follow_core_ignore_case() {
        let policy = policy_with(None, BuiltinExcludeSet::ToolingV1);
        let tmp = tempfile::TempDir::new().unwrap();
        let mut candidates = vec![rel(".Conductor/state/key"), rel(".env")];
        filter_paths_with_case(&mut candidates, &policy, tmp.path(), true).unwrap();
        assert_eq!(candidates, vec![rel(".env")]);
    }

    #[test]
    fn level_walk_asks_both_matchers_at_each_level() {
        // The oracle's levels are the path and its non-empty parents, and
        // the kernel's verdict is "some level is selected by either
        // matcher": compare with that rule computed straight from
        // `Gitignore::matched`.
        let pattern_sets: &[(&[&str], &[&str])] = &[
            (TOOLING_V1_PATTERNS, &[]),
            (TOOLING_V1_PATTERNS, &["!.claude/settings.json"]),
            (TOOLING_V1_PATTERNS, &["!*", "*.tmp"]),
            (&[], &[".claude/", "!.claude/settings.json"]),
            (&[], &["a/", "!a/b/"]),
            (&[], &["*", "!keep"]),
            (&[], &["*.tmp", "!x/"]),
            (&[], &["/", "*/"]),
            (&[], &["**/node_modules/", "!**/node_modules/keep/**"]),
            (&[], &["logs/", "!logs/*.md", "logs/secret.md"]),
            (&[], &["/Root.ENV", "sub/*/deep"]),
            (&["src"], &["!src", "main.rs", "!src/"]),
        ];
        let paths = [
            ".claude/settings.json",
            ".Claude/x",
            "src/.git/config",
            "a/b/c",
            "a/c",
            "keep",
            "x/keep",
            "x/a.tmp",
            "y/a.tmp",
            "node_modules/keep/a",
            "node_modules/drop/a",
            "logs/readme.md",
            "logs/secret.md",
            "logs/a/b",
            "root.env",
            "sub/q/deep",
            "sub/q/deep/file",
            "src/main.rs",
            "a/b/a/b/c",
        ];
        for (builtin, extra) in pattern_sets {
            for case_insensitive in [false, true] {
                let excluder = Excluder {
                    builtin: compile(builtin.iter().copied(), "builtin", case_insensitive).unwrap(),
                    extras: compile(extra.iter().copied(), "extra", case_insensitive).unwrap(),
                };
                for matcher in [&excluder.builtin, &excluder.extras].into_iter().flatten() {
                    assert_eq!(matcher.path(), Path::new(MATCHER_ROOT));
                }
                for path in paths {
                    let levels: Vec<&Path> = Path::new(path)
                        .ancestors()
                        .filter(|level| !level.as_os_str().is_empty())
                        .collect();
                    assert_eq!(levels.len(), path.split('/').count());
                    for is_dir in [false, true] {
                        let expected = levels.iter().enumerate().any(|(l, level)| {
                            let level_is_dir = l > 0 || is_dir;
                            [&excluder.builtin, &excluder.extras]
                                .into_iter()
                                .flatten()
                                .any(|m| m.matched(level, level_is_dir).is_ignore())
                        });
                        let oracle = ExclusionLevels::new(&excluder, Path::new(path), is_dir);
                        assert_eq!(oracle.levels, levels);
                        assert_eq!(
                            excluder.excludes(&rel(path), is_dir),
                            expected,
                            "builtin {builtin:?}, extra {extra:?}, path {path:?}, \
                             is_dir {is_dir}, case_insensitive {case_insensitive}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn negated_extra_cannot_reinclude_guarded_path() {
        // Pins the tables of exclusion::
        // lemma_negated_extra_cannot_reinclude_guarded_path to `ignore`:
        // `.claude/settings.json` has two levels; the file matches only the
        // negated extra, `.claude` the built-in (and, under `!*`, the extra
        // too). The file is excluded either way.
        for (extra, dir_extra) in [
            ("!.claude/settings.json", None),
            ("!*", Some(MatchKind::Whitelist)),
        ] {
            let mut policy = policy_with(None, BuiltinExcludeSet::ToolingV1);
            policy.extra_excludes.push(extra.to_string());
            let excluder = build_excluder(&policy).unwrap().unwrap();
            let mut oracle =
                ExclusionLevels::new(&excluder, Path::new(".claude/settings.json"), false);
            assert_eq!(oracle.levels(), 2);
            let file = oracle.query_level(0);
            assert_eq!(file.builtin, None, "{extra}");
            assert_eq!(file.extra, Some(MatchKind::Whitelist), "{extra}");
            let dir = oracle.query_level(1);
            assert_eq!(dir.builtin, Some(MatchKind::Ignore), "{extra}");
            assert_eq!(dir.extra, dir_extra, "{extra}");
            assert!(exclusion::path_excluded(&mut oracle), "{extra}");
        }
    }

    #[test]
    fn native_case_alias_platforms_are_conservative() {
        assert_eq!(
            effective_case_insensitive(false),
            cfg!(any(target_os = "macos", windows))
        );
        assert!(effective_case_insensitive(true));
    }
}
