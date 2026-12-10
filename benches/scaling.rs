use std::collections::HashSet;
use std::fs;
use std::hint::black_box;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use tempfile::TempDir;
use waft::config::{CopyStrategy, SymlinkPolicy, WorktreeincludeSemantics};
use waft::context::{CommandKind, resolve_context};
use waft::eligibility_groups::EligibilityGroups;
use waft::error::Result as WaftResult;
use waft::fs::{CopyFileRequest, FileSystem};
use waft::git::{GitBackend, GitGix, IgnoreCheckRecord, WorktreeRecord};
use waft::model::{RepoContext, ValidationReport};
use waft::path::RepoRelPath;

const SMALL_SIZES: &[usize] = &[128, 512, 2_048];
const RULE_SIZES: &[usize] = &[16, 64, 256, 1_024];
const COMMENT_SIZES: &[usize] = &[0, 64, 1_024];
const DEPTH_SIZES: &[usize] = &[4, 16, 64, 128];
const VALIDATION_SIZES: &[usize] = &[64, 256, 1_024];
const NEGATION_SIZES: &[usize] = &[10_000, 30_000, 100_000];
const REPEATED_PATTERN_SIZES: &[usize] = &[1_024, 4_096, 16_384];
const PLANNER_SIZES: &[usize] = &[128, 512, 2_048, 8_192];
const WORKTREE_SIZES: &[usize] = &[100, 1_000, 5_000, 10_000];
const LONG_PREFIX_TREE_SIZES: &[usize] = &[1_024, 4_096, 16_384];
const LINT_PREFIX_LENGTHS: &[usize] = &[16, 256, 4_096];
const LINT_PREFIX_PATTERNS: usize = 256;

/// The directory prefix shared by every long-prefix lint pattern (issue #69).
const LONG_SHARED_PREFIX: &str =
    "build/generated-artifacts/very-long-shared-component-name/other-component/cache/content/";

fn criterion_config() -> Criterion {
    Criterion::default()
        .sample_size(10)
        .warm_up_time(Duration::from_millis(250))
        .measurement_time(Duration::from_secs(1))
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn init_git_repo(root: &Path) {
    let status = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["init", "-q"])
        .status()
        .expect("failed to spawn git init");
    assert!(status.success(), "git init failed");
}

fn repo_rel(root: &Path, rel: &str) -> RepoRelPath {
    RepoRelPath::normalize(Path::new(rel), root).unwrap()
}

fn make_deep_rel(index: usize, depth: usize) -> String {
    let mut parts: Vec<String> = (0..depth).map(|i| format!("d{i:03}")).collect();
    parts.push(format!("file_{index:05}.env"));
    parts.join("/")
}

struct RuleCountFixture {
    _tmp: TempDir,
    root: PathBuf,
}

impl RuleCountFixture {
    fn new(rules: usize) -> Self {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        let mut content = String::new();
        for i in 0..rules.saturating_sub(1) {
            content.push_str(&format!("never_{i:05}.tmp\n"));
        }
        content.push_str("target.env\n");
        write_file(&root.join(".worktreeinclude"), &content);
        Self { _tmp: tmp, root }
    }
}

/// One active rule after `comments` long first-column comment lines.
struct CommentFixture {
    _tmp: TempDir,
    root: PathBuf,
}

impl CommentFixture {
    fn new(comments: usize) -> Self {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        let comment = format!("# {}\n", "Repository selection notes. ".repeat(5));
        write_file(
            &root.join(".worktreeinclude"),
            &format!("{}*.env\n", comment.repeat(comments)),
        );
        Self { _tmp: tmp, root }
    }
}

struct DepthFixture {
    _tmp: TempDir,
    root: PathBuf,
    rel_path: String,
}

impl DepthFixture {
    fn positive(depth: usize) -> Self {
        Self::new(depth, false)
    }

    fn negation_worst_case(depth: usize) -> Self {
        Self::new(depth, true)
    }

    fn new(depth: usize, negation_worst_case: bool) -> Self {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();

        write_file(&root.join(".worktreeinclude"), "never_root.tmp\n");

        let mut current = root.clone();
        let mut parts = Vec::new();
        for i in 0..depth {
            parts.push(format!("d{i:03}"));
            current.push(parts.last().unwrap());
            fs::create_dir_all(&current).unwrap();

            let content = if negation_worst_case && i + 1 == depth {
                "never_deep.tmp\n!leaf.env\n"
            } else if negation_worst_case {
                "never_deep.tmp\n"
            } else {
                "*.env\n"
            };
            write_file(&current.join(".worktreeinclude"), content);
        }

        parts.push("leaf.env".to_string());
        Self {
            _tmp: tmp,
            root,
            rel_path: parts.join("/"),
        }
    }
}

struct CandidateFixture {
    _tmp: TempDir,
    root: PathBuf,
}

impl CandidateFixture {
    fn new(files: usize) -> Self {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        init_git_repo(&root);
        write_file(&root.join(".worktreeinclude"), "*.env\n");
        write_file(&root.join(".gitignore"), "*.env\n");
        for i in 0..files {
            write_file(&root.join(format!("file_{i:05}.env")), "value\n");
        }
        Self { _tmp: tmp, root }
    }
}

struct ValidationFixture {
    _tmp: TempDir,
    ctx: RepoContext,
}

impl ValidationFixture {
    fn unique_patterns(patterns: usize) -> Self {
        let mut content = String::new();
        for i in 0..patterns {
            content.push_str(&format!("path_{i:05}/file.env\n"));
        }
        Self::with_worktreeinclude(content)
    }

    /// `lines / 2` copies of one pattern followed by `lines / 2` copies of
    /// another: two distinct patterns however many lines (issue #74).
    fn two_repeated_patterns(lines: usize) -> Self {
        let mut content = "a.env\n".repeat(lines / 2);
        content.push_str(&"b.env\n".repeat(lines / 2));
        Self::with_worktreeinclude(content)
    }

    fn shadowed_negations(patterns: usize) -> Self {
        let mut content = String::new();
        for i in 0..patterns {
            content.push_str(&format!("dir_{i:05}/\n"));
        }
        for i in 0..patterns {
            content.push_str(&format!("!dir_{i:05}/keep.env\n"));
        }
        Self::with_worktreeinclude(content)
    }

    /// Repeated negations interspersed with comments, blank lines and
    /// ordinary patterns, and no literal directory exclusion at all. Every
    /// line repeats one of the first few, so duplicate detection stops early
    /// and the shadow check is the only scan that could grow with the file.
    fn negations_without_dir_exclusions(lines: usize) -> Self {
        const CYCLE: [&str; 5] = ["!keep.env", "# comment", "", "*.log", "!other/keep.env"];
        let mut content = String::new();
        for i in 0..lines {
            content.push_str(CYCLE[i % CYCLE.len()]);
            content.push('\n');
        }
        Self::with_worktreeinclude(content)
    }

    /// Distinct patterns that share a long directory prefix, so every
    /// duplicate-check comparison runs through the whole prefix.
    fn long_common_prefix(patterns: usize) -> Self {
        let mut content = String::new();
        for i in 0..patterns {
            content.push_str(&format!("{LONG_SHARED_PREFIX}file_{i:08}.tmp\n"));
        }
        Self::with_worktreeinclude(content)
    }

    fn with_worktreeinclude(content: String) -> Self {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        write_file(&root.join(".worktreeinclude"), &content);
        let ctx = RepoContext {
            source_root: root.clone(),
            dest_root: None,
            main_worktree: root.clone(),
            known_worktrees: vec![root],
            core_ignore_case: false,
        };
        Self { _tmp: tmp, ctx }
    }
}

#[derive(Debug, Default)]
struct NoConfigGit;

impl GitBackend for NoConfigGit {
    fn show_toplevel(&self, _path: &Path) -> WaftResult<PathBuf> {
        unreachable!("validation benchmark only reads config")
    }

    fn list_worktrees(&self, _source_root: &Path) -> WaftResult<Vec<WorktreeRecord>> {
        unreachable!("validation benchmark only reads config")
    }

    fn tracked_paths(
        &self,
        _source_root: &Path,
        _paths: &[RepoRelPath],
    ) -> WaftResult<HashSet<RepoRelPath>> {
        unreachable!("validation benchmark only reads config")
    }

    fn gitlinks(&self, _source_root: &Path) -> WaftResult<HashSet<String>> {
        // The validation walk asks which paths are submodules; the fixture
        // has none.
        Ok(HashSet::new())
    }

    fn check_ignore(
        &self,
        _source_root: &Path,
        _paths: &[RepoRelPath],
    ) -> WaftResult<Vec<IgnoreCheckRecord>> {
        unreachable!("validation benchmark only reads config")
    }

    fn list_worktreeinclude_candidates(
        &self,
        _source_root: &Path,
        _semantics: WorktreeincludeSemantics,
        _symlink_policy: SymlinkPolicy,
    ) -> WaftResult<Vec<RepoRelPath>> {
        unreachable!("validation benchmark only reads config")
    }

    fn list_ignored_untracked(&self, _source_root: &Path) -> WaftResult<Vec<RepoRelPath>> {
        unreachable!("validation benchmark only reads config")
    }

    fn worktreeinclude_exists_anywhere(
        &self,
        _source_root: &Path,
        _symlink_policy: SymlinkPolicy,
    ) -> WaftResult<bool> {
        unreachable!("validation benchmark only reads config")
    }

    fn read_bool_config(&self, _source_root: &Path, _key: &str) -> WaftResult<bool> {
        Ok(false)
    }

    fn read_config(&self, _source_root: &Path, _key: &str) -> WaftResult<Option<String>> {
        Ok(None)
    }
}

struct PlannerFixture {
    ctx: RepoContext,
    eligible: Vec<RepoRelPath>,
    fs: BenchFs,
    git: EmptyTrackedGit,
}

impl PlannerFixture {
    fn new(paths: usize, depth: usize) -> Self {
        let source_root = PathBuf::from("/tmp/waft-bench/source");
        let dest_root = PathBuf::from("/tmp/waft-bench/dest");
        let mut source_files = HashSet::new();
        let mut eligible = Vec::with_capacity(paths);

        for i in 0..paths {
            let rel = if depth == 0 {
                format!("file_{i:05}.env")
            } else {
                make_deep_rel(i, depth)
            };
            let path = repo_rel(&source_root, &rel);
            source_files.insert(path.to_path(&source_root));
            eligible.push(path);
        }

        let ctx = RepoContext {
            source_root: source_root.clone(),
            dest_root: Some(dest_root),
            main_worktree: source_root,
            known_worktrees: Vec::new(),
            core_ignore_case: false,
        };
        Self {
            ctx,
            eligible,
            fs: BenchFs {
                source_files,
                dest_files: HashSet::new(),
                symlink_dirs: HashSet::new(),
            },
            git: EmptyTrackedGit,
        }
    }
}

struct ManifestFixture {
    _tmp: TempDir,
    ctx: RepoContext,
    eligible: Vec<RepoRelPath>,
    fs: BenchFs,
    git: EmptyTrackedGit,
}

impl ManifestFixture {
    fn safe_tree(files: usize) -> Self {
        Self::new(files, false)
    }

    fn blocker_tree(files: usize) -> Self {
        Self::new(files, true)
    }

    fn new(files: usize, with_blocker: bool) -> Self {
        let tmp = TempDir::new().unwrap();
        let source_root = tmp.path().join("source");
        let dest_root = tmp.path().join("dest");
        fs::create_dir_all(&source_root).unwrap();
        fs::create_dir_all(&dest_root).unwrap();

        let mut source_files = HashSet::new();
        let mut eligible = Vec::with_capacity(files);
        for i in 0..files {
            let rel = format!("cfg/file_{i:05}.env");
            let abs = source_root.join(&rel);
            write_file(&abs, "value\n");
            let path = repo_rel(&source_root, &rel);
            source_files.insert(path.to_path(&source_root));
            eligible.push(path);
        }
        if with_blocker {
            write_file(&source_root.join("cfg/sentinel.txt"), "tracked\n");
        }

        let ctx = RepoContext {
            source_root: source_root.clone(),
            dest_root: Some(dest_root),
            main_worktree: source_root,
            known_worktrees: Vec::new(),
            core_ignore_case: false,
        };

        Self {
            _tmp: tmp,
            ctx,
            eligible,
            fs: BenchFs {
                source_files,
                dest_files: HashSet::new(),
                symlink_dirs: HashSet::new(),
            },
            git: EmptyTrackedGit,
        }
    }
}

#[derive(Debug)]
struct BenchFs {
    source_files: HashSet<PathBuf>,
    dest_files: HashSet<PathBuf>,
    symlink_dirs: HashSet<PathBuf>,
}

impl FileSystem for BenchFs {
    fn exists(&self, path: &Path) -> bool {
        self.source_files.contains(path) || self.dest_files.contains(path)
    }

    fn is_file(&self, path: &Path) -> bool {
        self.source_files.contains(path) || self.dest_files.contains(path)
    }

    fn is_dir(&self, path: &Path) -> bool {
        !self.is_file(path)
    }

    fn is_symlink(&self, path: &Path) -> bool {
        self.symlink_dirs.contains(path)
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        if self.is_file(path) {
            Ok(Vec::new())
        } else {
            Err(io::Error::new(io::ErrorKind::NotFound, "not found"))
        }
    }

    fn parent_has_symlink(&self, path: &Path) -> bool {
        let mut current = path.to_path_buf();
        while let Some(parent) = current.parent() {
            if parent == current {
                break;
            }
            if self.symlink_dirs.contains(parent) {
                return true;
            }
            current = parent.to_path_buf();
        }
        false
    }

    fn copy_file(
        &self,
        _request: CopyFileRequest<'_>,
        before_publish: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<waft::model::PublishOutcome> {
        before_publish()?;
        Ok(waft::model::PublishOutcome::Created)
    }
}

#[derive(Debug, Default)]
struct EmptyTrackedGit;

impl GitBackend for EmptyTrackedGit {
    fn show_toplevel(&self, _path: &Path) -> WaftResult<PathBuf> {
        unreachable!("planner benchmark only checks tracked paths")
    }

    fn list_worktrees(&self, _source_root: &Path) -> WaftResult<Vec<WorktreeRecord>> {
        unreachable!("planner benchmark only checks tracked paths")
    }

    fn tracked_paths(
        &self,
        _source_root: &Path,
        _paths: &[RepoRelPath],
    ) -> WaftResult<HashSet<RepoRelPath>> {
        Ok(HashSet::new())
    }

    fn gitlinks(&self, _source_root: &Path) -> WaftResult<HashSet<String>> {
        Ok(HashSet::new())
    }

    fn check_ignore(
        &self,
        _source_root: &Path,
        _paths: &[RepoRelPath],
    ) -> WaftResult<Vec<IgnoreCheckRecord>> {
        unreachable!("planner benchmark only checks tracked paths")
    }

    fn list_worktreeinclude_candidates(
        &self,
        _source_root: &Path,
        _semantics: WorktreeincludeSemantics,
        _symlink_policy: SymlinkPolicy,
    ) -> WaftResult<Vec<RepoRelPath>> {
        unreachable!("planner benchmark only checks tracked paths")
    }

    fn list_ignored_untracked(&self, _source_root: &Path) -> WaftResult<Vec<RepoRelPath>> {
        unreachable!("planner benchmark only checks tracked paths")
    }

    fn worktreeinclude_exists_anywhere(
        &self,
        _source_root: &Path,
        _symlink_policy: SymlinkPolicy,
    ) -> WaftResult<bool> {
        unreachable!("planner benchmark only checks tracked paths")
    }

    fn read_bool_config(&self, _source_root: &Path, _key: &str) -> WaftResult<bool> {
        unreachable!("planner benchmark only checks tracked paths")
    }

    fn read_config(&self, _source_root: &Path, _key: &str) -> WaftResult<Option<String>> {
        unreachable!("planner benchmark only checks tracked paths")
    }
}

fn bench_worktreeinclude_rule_count(c: &mut Criterion) {
    let fixtures: Vec<_> = RULE_SIZES
        .iter()
        .copied()
        .map(|size| (size, RuleCountFixture::new(size)))
        .collect();
    let mut group = c.benchmark_group("worktreeinclude_explain_root_rule_count");
    for (rules, fixture) in &fixtures {
        group.throughput(Throughput::Elements(*rules as u64));
        group.bench_with_input(BenchmarkId::from_parameter(rules), fixture, |b, fixture| {
            b.iter(|| {
                black_box(waft::worktreeinclude::explain(
                    black_box(&fixture.root),
                    black_box("target.env"),
                    false,
                    false,
                    SymlinkPolicy::Follow,
                ))
            });
        });
    }
    group.finish();
}

fn bench_worktreeinclude_comment_count(c: &mut Criterion) {
    let fixtures: Vec<_> = COMMENT_SIZES
        .iter()
        .copied()
        .map(|size| (size, CommentFixture::new(size)))
        .collect();
    let mut group = c.benchmark_group("worktreeinclude_root_only_comment_count");
    for (comments, fixture) in &fixtures {
        group.bench_with_input(
            BenchmarkId::from_parameter(comments),
            fixture,
            |b, fixture| {
                b.iter(|| {
                    black_box(waft::worktreeinclude::evaluate_root_only(
                        black_box(&fixture.root),
                        black_box("file_00001.env"),
                        false,
                        false,
                        SymlinkPolicy::Follow,
                    ))
                });
            },
        );
    }
    group.finish();
}

fn bench_worktreeinclude_depth(c: &mut Criterion) {
    let positive_fixtures: Vec<_> = DEPTH_SIZES
        .iter()
        .copied()
        .map(|depth| (depth, DepthFixture::positive(depth)))
        .collect();
    let negation_fixtures: Vec<_> = DEPTH_SIZES
        .iter()
        .copied()
        .map(|depth| (depth, DepthFixture::negation_worst_case(depth)))
        .collect();

    let mut positive = c.benchmark_group("worktreeinclude_explain_nested_depth_positive");
    for (depth, fixture) in &positive_fixtures {
        positive.throughput(Throughput::Elements(*depth as u64));
        positive.bench_with_input(BenchmarkId::from_parameter(depth), fixture, |b, fixture| {
            b.iter(|| {
                black_box(waft::worktreeinclude::explain(
                    black_box(&fixture.root),
                    black_box(&fixture.rel_path),
                    false,
                    false,
                    SymlinkPolicy::Follow,
                ))
            });
        });
    }
    positive.finish();

    let mut negation = c.benchmark_group("worktreeinclude_explain_nested_depth_negation_scan");
    for (depth, fixture) in &negation_fixtures {
        negation.throughput(Throughput::Elements(*depth as u64));
        negation.bench_with_input(BenchmarkId::from_parameter(depth), fixture, |b, fixture| {
            b.iter(|| {
                black_box(waft::worktreeinclude::explain(
                    black_box(&fixture.root),
                    black_box(&fixture.rel_path),
                    false,
                    false,
                    SymlinkPolicy::Follow,
                ))
            });
        });
    }
    negation.finish();
}

fn bench_candidate_enumeration(c: &mut Criterion) {
    let fixtures: Vec<_> = SMALL_SIZES
        .iter()
        .copied()
        .map(|files| (files, CandidateFixture::new(files)))
        .collect();
    let backend = GitGix::new();

    let mut group = c.benchmark_group("candidate_enumeration_gix_file_count");
    for (files, fixture) in &fixtures {
        group.throughput(Throughput::Elements(*files as u64));
        group.bench_with_input(BenchmarkId::from_parameter(files), fixture, |b, fixture| {
            b.iter(|| {
                let candidates = backend
                    .list_worktreeinclude_candidates(
                        black_box(&fixture.root),
                        WorktreeincludeSemantics::Git,
                        SymlinkPolicy::Follow,
                    )
                    .unwrap();
                black_box(candidates.len())
            });
        });
    }
    group.finish();
}

fn bench_validation(c: &mut Criterion) {
    let unique_fixtures: Vec<_> = VALIDATION_SIZES
        .iter()
        .copied()
        .map(|patterns| (patterns, ValidationFixture::unique_patterns(patterns)))
        .collect();
    let shadowed_fixtures: Vec<_> = VALIDATION_SIZES
        .iter()
        .copied()
        .map(|patterns| (patterns, ValidationFixture::shadowed_negations(patterns)))
        .collect();
    let long_prefix_fixtures: Vec<_> = VALIDATION_SIZES
        .iter()
        .copied()
        .map(|patterns| (patterns, ValidationFixture::long_common_prefix(patterns)))
        .collect();
    let git = NoConfigGit;

    let mut unique = c.benchmark_group("validate_unique_rule_count");
    for (patterns, fixture) in &unique_fixtures {
        unique.throughput(Throughput::Elements(*patterns as u64));
        unique.bench_with_input(
            BenchmarkId::from_parameter(patterns),
            fixture,
            |b, fixture| {
                b.iter(|| {
                    black_box(waft::validate::validate(
                        black_box(&fixture.ctx),
                        &git,
                        SymlinkPolicy::Follow,
                    ))
                });
            },
        );
    }
    unique.finish();

    let mut shadowed = c.benchmark_group("validate_shadowed_negation_rule_count");
    for (patterns, fixture) in &shadowed_fixtures {
        shadowed.throughput(Throughput::Elements(*patterns as u64));
        shadowed.bench_with_input(
            BenchmarkId::from_parameter(patterns),
            fixture,
            |b, fixture| {
                b.iter(|| {
                    black_box(waft::validate::validate(
                        black_box(&fixture.ctx),
                        &git,
                        SymlinkPolicy::Follow,
                    ))
                });
            },
        );
    }
    shadowed.finish();

    let negation_fixtures: Vec<_> = NEGATION_SIZES
        .iter()
        .copied()
        .map(|lines| {
            (
                lines,
                ValidationFixture::negations_without_dir_exclusions(lines),
            )
        })
        .collect();
    let mut negations = c.benchmark_group("validate_negations_without_dir_exclusions");
    for (lines, fixture) in &negation_fixtures {
        negations.throughput(Throughput::Elements(*lines as u64));
        negations.bench_with_input(BenchmarkId::from_parameter(lines), fixture, |b, fixture| {
            b.iter(|| {
                black_box(waft::validate::validate(
                    black_box(&fixture.ctx),
                    &git,
                    SymlinkPolicy::Follow,
                ))
            });
        });
    }
    negations.finish();

    let repeated_fixtures: Vec<_> = REPEATED_PATTERN_SIZES
        .iter()
        .copied()
        .map(|lines| (lines, ValidationFixture::two_repeated_patterns(lines)))
        .collect();
    let mut repeated = c.benchmark_group("validate_two_repeated_patterns_line_count");
    for (lines, fixture) in &repeated_fixtures {
        repeated.throughput(Throughput::Elements(*lines as u64));
        repeated.bench_with_input(BenchmarkId::from_parameter(lines), fixture, |b, fixture| {
            b.iter(|| {
                black_box(waft::validate::validate(
                    black_box(&fixture.ctx),
                    &git,
                    SymlinkPolicy::Follow,
                ))
            });
        });
    }
    repeated.finish();
    let mut long_prefix = c.benchmark_group("validate_long_common_prefix_rule_count");
    for (patterns, fixture) in &long_prefix_fixtures {
        long_prefix.throughput(Throughput::Elements(*patterns as u64));
        long_prefix.bench_with_input(
            BenchmarkId::from_parameter(patterns),
            fixture,
            |b, fixture| {
                b.iter(|| {
                    black_box(waft::validate::validate(
                        black_box(&fixture.ctx),
                        &git,
                        SymlinkPolicy::Follow,
                    ))
                });
            },
        );
    }
    long_prefix.finish();
}

/// Duplicate detection in the verified linter as the prefix every distinct
/// pattern shares grows, at a fixed pattern count. Each comparison walks the
/// shared prefix, so this isolates the cost of pattern equality (issue #69).
fn bench_lint_common_prefix_length(c: &mut Criterion) {
    let fixtures: Vec<(usize, Vec<Vec<u8>>)> = LINT_PREFIX_LENGTHS
        .iter()
        .copied()
        .map(|prefix_len| {
            let prefix = "p/".repeat(prefix_len / 2);
            let lines = (0..LINT_PREFIX_PATTERNS)
                .map(|i| format!("{prefix}file_{i:08}.tmp").into_bytes())
                .collect();
            (prefix_len, lines)
        })
        .collect();

    let mut group = c.benchmark_group("lint_common_prefix_length");
    for (prefix_len, lines) in &fixtures {
        let line_refs: Vec<&[u8]> = lines.iter().map(Vec::as_slice).collect();
        group.throughput(Throughput::Bytes(
            lines.iter().map(|line| line.len() as u64).sum(),
        ));
        group.bench_with_input(
            BenchmarkId::from_parameter(prefix_len),
            &line_refs,
            |b, line_refs| {
                b.iter(|| black_box(waft_verified::lint::lint_lines(black_box(line_refs))));
            },
        );
    }
    group.finish();
}

fn bench_planner(c: &mut Criterion) {
    let flat_fixtures: Vec<_> = PLANNER_SIZES
        .iter()
        .copied()
        .map(|paths| (paths, PlannerFixture::new(paths, 0)))
        .collect();
    let deep_fixtures: Vec<_> = SMALL_SIZES
        .iter()
        .copied()
        .map(|paths| (paths, PlannerFixture::new(paths, 32)))
        .collect();

    let mut flat = c.benchmark_group("planner_missing_dest_file_count_flat");
    for (paths, fixture) in &flat_fixtures {
        flat.throughput(Throughput::Elements(*paths as u64));
        flat.bench_with_input(BenchmarkId::from_parameter(paths), fixture, |b, fixture| {
            b.iter_batched(
                || fixture.eligible.clone(),
                |eligible| {
                    let plan = waft::planner::plan(
                        black_box(&fixture.ctx),
                        ValidationReport::default(),
                        EligibilityGroups::from_files(black_box(eligible)),
                        &fixture.git,
                        &fixture.fs,
                        false,
                        true,
                    )
                    .unwrap();
                    black_box(plan.entries.len())
                },
                BatchSize::LargeInput,
            );
        });
    }
    flat.finish();

    let mut deep = c.benchmark_group("planner_missing_dest_file_count_depth_32");
    for (paths, fixture) in &deep_fixtures {
        deep.throughput(Throughput::Elements(*paths as u64));
        deep.bench_with_input(BenchmarkId::from_parameter(paths), fixture, |b, fixture| {
            b.iter_batched(
                || fixture.eligible.clone(),
                |eligible| {
                    let plan = waft::planner::plan(
                        black_box(&fixture.ctx),
                        ValidationReport::default(),
                        EligibilityGroups::from_files(black_box(eligible)),
                        &fixture.git,
                        &fixture.fs,
                        false,
                        true,
                    )
                    .unwrap();
                    black_box(plan.entries.len())
                },
                BatchSize::LargeInput,
            );
        });
    }
    deep.finish();
}

fn bench_checked_manifest_execution(c: &mut Criterion) {
    let fixtures = vec![
        ("eligible-only", ManifestFixture::safe_tree(2_048)),
        ("mixed-source", ManifestFixture::blocker_tree(2_048)),
    ];

    let mut group = c.benchmark_group("copy_plan_execute_checked_manifest");
    for (case, fixture) in &fixtures {
        group.throughput(Throughput::Elements(fixture.eligible.len() as u64));
        group.bench_with_input(BenchmarkId::from_parameter(case), fixture, |b, fixture| {
            b.iter_batched(
                || fixture.eligible.clone(),
                |eligible| {
                    let groups = waft::eligibility_groups::compute(
                        black_box(&fixture.ctx.source_root),
                        black_box(eligible),
                        black_box(&HashSet::new()),
                        black_box(false),
                    )
                    .unwrap();
                    let plan = waft::planner::plan(
                        black_box(&fixture.ctx),
                        ValidationReport::default(),
                        black_box(groups),
                        &fixture.git,
                        &fixture.fs,
                        false,
                        false,
                    )
                    .unwrap();
                    let report = waft::executor::execute(
                        &plan,
                        &fixture.fs,
                        &fixture.git,
                        CopyStrategy::SimpleCopy,
                    );
                    black_box((plan.entries.len(), report.copied))
                },
                BatchSize::LargeInput,
            );
        });
    }
    group.finish();
}

/// In-memory worktree family for context resolution: `list_worktrees`
/// returns every record, `show_toplevel` echoes its input and the checkout
/// does not fold case. Nothing else is called.
struct WorktreeFamilyGit {
    worktrees: Vec<WorktreeRecord>,
}

impl WorktreeFamilyGit {
    fn new(count: usize) -> Self {
        let worktrees = (0..count)
            .map(|i| WorktreeRecord {
                path: PathBuf::from(format!("/home/agent/projects/worktrees/task-{i:05}")),
                is_main: i == 0,
                is_bare: false,
            })
            .collect();
        Self { worktrees }
    }
}

impl GitBackend for WorktreeFamilyGit {
    fn show_toplevel(&self, path: &Path) -> WaftResult<PathBuf> {
        Ok(path.to_path_buf())
    }

    fn list_worktrees(&self, _source_root: &Path) -> WaftResult<Vec<WorktreeRecord>> {
        Ok(self.worktrees.clone())
    }

    fn tracked_paths(
        &self,
        _source_root: &Path,
        _paths: &[RepoRelPath],
    ) -> WaftResult<HashSet<RepoRelPath>> {
        unreachable!("context benchmark only resolves roots")
    }

    fn gitlinks(&self, _source_root: &Path) -> WaftResult<HashSet<String>> {
        unreachable!("context benchmark only resolves roots")
    }

    fn check_ignore(
        &self,
        _source_root: &Path,
        _paths: &[RepoRelPath],
    ) -> WaftResult<Vec<IgnoreCheckRecord>> {
        unreachable!("context benchmark only resolves roots")
    }

    fn list_worktreeinclude_candidates(
        &self,
        _source_root: &Path,
        _semantics: WorktreeincludeSemantics,
        _symlink_policy: SymlinkPolicy,
    ) -> WaftResult<Vec<RepoRelPath>> {
        unreachable!("context benchmark only resolves roots")
    }

    fn list_ignored_untracked(&self, _source_root: &Path) -> WaftResult<Vec<RepoRelPath>> {
        unreachable!("context benchmark only resolves roots")
    }

    fn worktreeinclude_exists_anywhere(
        &self,
        _source_root: &Path,
        _symlink_policy: SymlinkPolicy,
    ) -> WaftResult<bool> {
        unreachable!("context benchmark only resolves roots")
    }

    fn read_bool_config(&self, _source_root: &Path, _key: &str) -> WaftResult<bool> {
        Ok(false)
    }

    fn read_config(&self, _source_root: &Path, _key: &str) -> WaftResult<Option<String>> {
        Ok(None)
    }
}

/// Context resolution as the worktree family grows: copy from the first
/// (main) record into the last. Every record is interned once, so this
/// exposes any per-record cost that grows with the family (issue #71).
fn bench_context_resolution(c: &mut Criterion) {
    let mut group = c.benchmark_group("context/worktree_count");
    for &count in WORKTREE_SIZES {
        let git = WorktreeFamilyGit::new(count);
        let source = git.worktrees[0].path.clone();
        let dest = git.worktrees[count - 1].path.clone();
        group.throughput(Throughput::Elements(count as u64));
        group.bench_with_input(BenchmarkId::from_parameter(count), &count, |b, _| {
            b.iter(|| {
                let ctx = resolve_context(
                    black_box(&git),
                    Some(source.as_path()),
                    Some(dest.as_path()),
                    None,
                    CommandKind::Copy,
                )
                .unwrap();
                assert_eq!(ctx.dest_root.as_deref(), Some(dest.as_path()));
                black_box(ctx)
            });
        });
    }
    group.finish();
}

/// A 512-byte relative directory made of four valid 127-byte names, so
/// neighbouring paths under it share at least 512 bytes.
fn long_prefix_dir() -> String {
    (0..4u8)
        .map(|d| char::from(b'a' + d).to_string().repeat(127))
        .collect::<Vec<_>>()
        .join("/")
}

struct LongPrefixTreeFixture {
    _tmp: TempDir,
    root: PathBuf,
    eligible: Vec<RepoRelPath>,
}

impl LongPrefixTreeFixture {
    fn new(files: usize) -> Self {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        let dir = long_prefix_dir();
        fs::create_dir_all(root.join(&dir)).unwrap();
        let mut eligible = Vec::with_capacity(files);
        for i in 0..files {
            let rel = format!("{dir}/file-{i:08}.env");
            fs::write(root.join(&rel), "").unwrap();
            eligible.push(repo_rel(&root, &rel));
        }
        Self {
            _tmp: tmp,
            root,
            eligible,
        }
    }
}

/// Complete grouping over real files under a 512-byte prefix, where the
/// whole directory is promoted and every eligible path is covered, so the
/// covered and eligible sets are the same size. Linear scaling here means
/// the remaining-file subtraction merges the sets rather than searching one
/// per element of the other.
fn bench_grouping_long_prefix_tree(c: &mut Criterion) {
    let fixtures: Vec<(usize, LongPrefixTreeFixture)> = LONG_PREFIX_TREE_SIZES
        .iter()
        .map(|&files| (files, LongPrefixTreeFixture::new(files)))
        .collect();
    let mut group = c.benchmark_group("eligibility_groups_long_prefix_tree");
    for (files, fixture) in &fixtures {
        group.throughput(Throughput::Elements(*files as u64));
        group.bench_with_input(BenchmarkId::from_parameter(files), fixture, |b, fixture| {
            b.iter_batched(
                || fixture.eligible.clone(),
                |eligible| {
                    waft::eligibility_groups::compute(
                        black_box(&fixture.root),
                        black_box(eligible),
                        black_box(&HashSet::new()),
                        black_box(false),
                    )
                    .unwrap()
                },
                BatchSize::LargeInput,
            );
        });
    }
    group.finish();
}

criterion_group! {
    name = benches;
    config = criterion_config();
    targets =
        bench_worktreeinclude_rule_count,
        bench_worktreeinclude_comment_count,
        bench_worktreeinclude_depth,
        bench_candidate_enumeration,
        bench_validation,
        bench_lint_common_prefix_length,
        bench_planner,
        bench_checked_manifest_execution,
        bench_context_resolution,
        bench_grouping_long_prefix_tree
}
criterion_main!(benches);
