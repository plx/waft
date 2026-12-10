# Scaling Benchmarks

These benchmarks are local characterization tools, not CI gates. They are
intended to make size-sensitive behavior obvious enough to spot accidentally
quadratic or otherwise unfavorable scaling before optimizing.

Run them with:

```sh
cargo bench --bench scaling
```

Criterion writes detailed reports under `target/criterion/`. The benchmark
groups cover:

- `.worktreeinclude` explanation as rule count grows.
- Root-only `.worktreeinclude` evaluation as the number of comment lines
  before one active rule grows (comments are skipped before decoding).
- `.worktreeinclude` explanation as nested rule depth grows.
- A negation-heavy nested case that exercises ancestor checks.
- Default gix candidate enumeration as file count grows.
- Validation of large rule files, including duplicate/shadowed-negation lint
  scans, 10,000 to 100,000 repeated negations with no literal directory
  exclusion, whose shadow check should cost nothing, distinct patterns that
  share a long directory prefix, and long runs of a few repeated patterns,
  whose duplicate search should stay linear in the line count.
- Duplicate detection in the verified linter as the shared prefix of distinct
  patterns grows (`lint_common_prefix_length`), which isolates the cost of
  pattern equality.
- Copy planning as eligible path count and path depth grow.
- Context resolution (`resolve_context` for `copy`) as the number of listed
  worktrees grows, with an in-memory Git backend.
- Complete eligibility grouping over real files that share a 512-byte
  prefix, where a whole directory is promoted, so the remaining-file
  subtraction runs on sets of the same size.
