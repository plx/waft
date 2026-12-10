//! Verified kernel: the policy exclusion verdict and its case policy.
//!
//! # What it decides
//!
//! [`path_excluded`] decides whether the exclusion filter
//! (`policy_filter::filter_paths_with_case`) drops a candidate. The built-in
//! patterns (for `tooling-v1`) and the user's `extra_excludes` are compiled
//! into two separate matchers, and the candidate is asked about level by
//! level: the path itself (as a directory only if it is one on disk), then
//! each parent directory, stopping before the empty path (the source root,
//! which Git never matches). Each level gets both matchers' verdicts. The
//! candidate is dropped iff some level is selected (a non-negated verdict) by
//! either matcher. Within one matcher and one level the last matching pattern
//! decides (in `ignore`), so a negated pattern only counts there: no extra
//! can negate a built-in exclusion, and no negation re-includes a path below
//! an excluded directory, as in Git.
//!
//! [`exclusion_folds_case`] decides whether exclusion matching folds case.
//!
//! # Theorems
//!
//! - `path_excluded` returns `spec_excluded`: some level is selected by the
//!   built-in or the extras matcher. Its query log shows it asks the levels
//!   in order, path first, and stops at the first selected level.
//! - `theorem_extras_cannot_negate_builtin`: if the built-in matcher selects
//!   any level, the candidate is excluded, and stays excluded whatever the
//!   extras matcher answers instead, at every level.
//! - `theorem_excluded_directory_excludes_subtree`: if a directory is
//!   excluded, so is every path below it. Negated patterns make no exception.
//! - `lemma_negated_extra_cannot_reinclude_guarded_path`: with the built-in
//!   `.claude/`, an extra `!.claude/settings.json` (negated at the path), or
//!   an extra `!*` (negated at every level), leaves `.claude/settings.json`
//!   excluded. Before this kernel's current specification, the first level
//!   with a verdict decided, and the path's own negation kept it.
//! - [`exclusion_folds_case`] folds case exactly when `core.ignoreCase`
//!   is set or the platform may alias case, so it is never less
//!   conservative than either.
//!
//! # Trust assumptions
//!
//! - [`LevelMatchOracle`]: production answers level `l` with
//!   `Gitignore::matched(level_l, is_dir_l)` on each of two compiled
//!   matchers, one built from the built-in patterns only and one from the
//!   extras only (glob semantics, last-match-wins within each pattern list
//!   and ASCII-only case folding stay in `ignore`/`globset`). The levels are
//!   the candidate and its `Path::parent` steps, without the final empty
//!   path. Both matchers are rooted at `/`, which `ignore` strips from a
//!   candidate only when the candidate begins with it, and a
//!   repository-relative candidate and its parents have no root: so `matched`
//!   sees each level unchanged, whatever source root the caller passed.
//! - Whether the path is a directory comes from the filesystem (`is_dir`).
//! - Whether the platform may alias differently-cased names is a
//!   compile-time platform fact supplied by production.

#[allow(unused_imports)]
use vstd::prelude::*;

verus! {

use crate::rules::precedence::MatchKind;

/// The two exclusion matchers' verdicts for one level of a candidate.
#[derive(Clone, Copy, Debug)]
pub struct LevelVerdicts {
    /// The built-in set's verdict (`None` without a built-in set).
    pub builtin: Option<MatchKind>,
    /// The extra excludes' verdict (`None` without extras).
    pub extra: Option<MatchKind>,
}

/// The exclusion matchers' per-level answers, implemented by production.
///
/// Trusted: `query_level(l)` returns the built-in matcher's and the extras
/// matcher's verdicts for level `l` of the candidate (0 is the path itself,
/// then each parent, the last being the top-level directory; the empty path
/// is not a level). The answers are a fixed function of `l`, and `queries` is
/// a ghost log of the levels asked, in order.
pub trait LevelMatchOracle {
    /// Number of levels (the path and its non-empty parents).
    spec fn spec_levels(&self) -> usize;

    /// The matchers' verdicts for level `l`.
    spec fn level_match(&self, l: usize) -> LevelVerdicts;

    /// Levels asked so far, in order.
    spec fn queries(&self) -> Seq<usize>;

    /// The number of levels.
    fn levels(&self) -> (k: usize)
        ensures
            k == self.spec_levels(),
    ;

    /// Ask both matchers about level `l`.
    fn query_level(&mut self, l: usize) -> (r: LevelVerdicts)
        requires
            l < old(self).spec_levels(),
        ensures
            r == old(self).level_match(l),
            final(self).queries() == old(self).queries().push(l),
            final(self).spec_levels() == old(self).spec_levels(),
            forall|h: usize| #[trigger] final(self).level_match(h) == old(self).level_match(h),
    ;
}

/// A level is excluded iff either matcher selects it.
pub open spec fn level_excludes(v: LevelVerdicts) -> bool {
    v.builtin == Some(MatchKind::Ignore) || v.extra == Some(MatchKind::Ignore)
}

/// A candidate is excluded iff one of its `k` levels is excluded.
///
/// A negated verdict excludes nothing and keeps nothing: it only matters in
/// `ignore`, where it can be the last match of its own matcher at its own
/// level.
pub open spec fn spec_excluded(lv: spec_fn(usize) -> LevelVerdicts, k: usize) -> bool {
    exists|l: usize| l < k && level_excludes(#[trigger] lv(l))
}

/// `l` is the first of the `k` levels (path first) that is excluded.
pub open spec fn is_first_excluded_level(lv: spec_fn(usize) -> LevelVerdicts, k: usize, l: usize) -> bool {
    &&& l < k
    &&& level_excludes(lv(l))
    &&& forall|h: usize| h < l ==> !level_excludes(#[trigger] lv(h))
}

/// The levels asked: up to and including the first excluded one, or all.
pub open spec fn level_trace(lv: spec_fn(usize) -> LevelVerdicts, k: usize) -> Seq<usize> {
    let asked = if exists|l: usize| is_first_excluded_level(lv, k, l) {
        (choose|l: usize| is_first_excluded_level(lv, k, l)) + 1
    } else {
        k as int
    };
    Seq::new(asked as nat, |h: int| h as usize)
}

/// The level answers of an oracle, as a plain function.
pub open spec fn lv_of<O: LevelMatchOracle>(o: &O) -> spec_fn(usize) -> LevelVerdicts {
    |l: usize| o.level_match(l)
}

/// The same built-in verdicts with the extras' verdicts replaced by `extra`.
pub open spec fn with_extras(
    lv: spec_fn(usize) -> LevelVerdicts,
    extra: spec_fn(usize) -> Option<MatchKind>,
) -> spec_fn(usize) -> LevelVerdicts {
    |l: usize| LevelVerdicts { builtin: lv(l).builtin, extra: extra(l) }
}

/// The first excluded level is unique.
pub proof fn lemma_first_excluded_level_unique(lv: spec_fn(usize) -> LevelVerdicts, k: usize, l1: usize, l2: usize)
    requires
        is_first_excluded_level(lv, k, l1),
        is_first_excluded_level(lv, k, l2),
    ensures
        l1 == l2,
{
    if l1 < l2 {
        assert(!level_excludes(lv(l1)));
    } else if l2 < l1 {
        assert(!level_excludes(lv(l2)));
    }
}

/// Whether either matcher selects a level.
fn verdicts_exclude(v: &LevelVerdicts) -> (r: bool)
    ensures
        r == level_excludes(*v),
{
    matches!(v.builtin, Some(MatchKind::Ignore)) || matches!(v.extra, Some(MatchKind::Ignore))
}

/// Decide whether the exclusion filter drops a candidate: walk from the
/// path up through its parents and stop at the first level either matcher
/// selects.
pub fn path_excluded<O: LevelMatchOracle>(o: &mut O) -> (r: bool)
    ensures
        r == spec_excluded(lv_of(old(o)), old(o).spec_levels()),
        final(o).queries() == old(o).queries() + level_trace(lv_of(old(o)), old(o).spec_levels()),
{
    let ghost o0 = *o;
    let ghost lv = lv_of(&o0);
    let k = o.levels();
    let mut l: usize = 0;
    assert(o.queries() =~= o0.queries() + Seq::new(0, |h: int| h as usize));
    while l < k
        invariant
            l <= k,
            o0 == *old(o),
            lv == lv_of(&o0),
            k == o0.spec_levels(),
            o.spec_levels() == k,
            forall|h: usize| #[trigger] o.level_match(h) == lv(h),
            forall|h: usize| h < l ==> !level_excludes(#[trigger] lv(h)),
            o.queries() == o0.queries() + Seq::new(l as nat, |h: int| h as usize),
        decreases k - l,
    {
        let verdicts = o.query_level(l);
        let excluded = verdicts_exclude(&verdicts);
        proof {
            assert(Seq::new((l + 1) as nat, |h: int| h as usize) =~= Seq::new(l as nat, |h: int| h as usize).push(
                l,
            ));
            if excluded {
                assert(is_first_excluded_level(lv, k, l));
                let f = choose|f: usize| is_first_excluded_level(lv, k, f);
                lemma_first_excluded_level_unique(lv, k, l, f);
                assert(o.queries() =~= o0.queries() + level_trace(lv, k));
            }
        }
        if excluded {
            return true;
        }
        l += 1;
    }
    proof {
        if exists|f: usize| is_first_excluded_level(lv, k, f) {
            let f = choose|f: usize| is_first_excluded_level(lv, k, f);
            assert(!level_excludes(lv(f)));
        }
        assert(o.queries() =~= o0.queries() + level_trace(lv, k));
    }
    false
}

/// Extras cannot negate the built-in set: when the built-in matcher selects
/// some level, the candidate is excluded, and it stays excluded with the
/// extras matcher's verdicts replaced by any others at every level, negated
/// ones included.
pub proof fn theorem_extras_cannot_negate_builtin(
    lv: spec_fn(usize) -> LevelVerdicts,
    extra: spec_fn(usize) -> Option<MatchKind>,
    k: usize,
    l: usize,
)
    requires
        l < k,
        lv(l).builtin == Some(MatchKind::Ignore),
    ensures
        spec_excluded(lv, k),
        spec_excluded(with_extras(lv, extra), k),
{
    assert(level_excludes(lv(l)));
    assert(level_excludes(with_extras(lv, extra)(l)));
}

/// Excluding a directory excludes its subtree: if directory `D` is
/// excluded and path `P` lies `d` levels below it (so `P`'s levels from
/// `d` on are `D`'s levels), then `P` is excluded too, whatever any
/// pattern, negated or not, says about `P` or the directories between them.
pub proof fn theorem_excluded_directory_excludes_subtree(
    lv_p: spec_fn(usize) -> LevelVerdicts,
    k_p: usize,
    lv_d: spec_fn(usize) -> LevelVerdicts,
    k_d: usize,
    d: usize,
)
    requires
        d + k_d == k_p,
        forall|h: usize| h < k_d ==> #[trigger] lv_p((d + h) as usize) == lv_d(h),
        spec_excluded(lv_d, k_d),
    ensures
        spec_excluded(lv_p, k_p),
{
    let f = choose|f: usize| f < k_d && level_excludes(#[trigger] lv_d(f));
    assert(lv_p((d + f) as usize) == lv_d(f));
    assert(level_excludes(lv_p((d + f) as usize)));
}

/// Levels of `.claude/settings.json` (a file) under the built-in `.claude/`
/// and an extra `!.claude/settings.json`: the path itself matches only the
/// negated extra, `.claude` only the built-in.
pub open spec fn guarded_settings_levels() -> spec_fn(usize) -> LevelVerdicts {
    |l: usize|
        if l == 0 {
            LevelVerdicts { builtin: None, extra: Some(MatchKind::Whitelist) }
        } else {
            LevelVerdicts { builtin: Some(MatchKind::Ignore), extra: None }
        }
}

/// The same levels under an extra `!*`, which matches both of them.
pub open spec fn guarded_settings_levels_negate_all() -> spec_fn(usize) -> LevelVerdicts {
    |l: usize|
        if l == 0 {
            LevelVerdicts { builtin: None, extra: Some(MatchKind::Whitelist) }
        } else {
            LevelVerdicts { builtin: Some(MatchKind::Ignore), extra: Some(MatchKind::Whitelist) }
        }
}

/// A negated extra exclude cannot re-include a path inside a
/// built-in-guarded directory: `.claude/settings.json` (two levels: the
/// file and `.claude`) is excluded under `!.claude/settings.json` and under
/// `!*`. (Under the earlier first-verdict walk the path's own negation
/// decided first and kept it.)
pub proof fn lemma_negated_extra_cannot_reinclude_guarded_path()
    ensures
        spec_excluded(guarded_settings_levels(), 2),
        spec_excluded(guarded_settings_levels_negate_all(), 2),
{
    assert(level_excludes(guarded_settings_levels()(1)));
    assert(level_excludes(guarded_settings_levels_negate_all()(1)));
}

/// Whether exclusion matching folds case: `core.ignoreCase` is only a
/// lower bound, because failing to exclude a file can copy a secret while
/// a spurious exclusion only withholds a file.
pub fn exclusion_folds_case(core_ignore_case: bool, platform_may_alias: bool) -> (r: bool)
    ensures
        r == (core_ignore_case || platform_may_alias),
{
    core_ignore_case || platform_may_alias
}

} // verus!
