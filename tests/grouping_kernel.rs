//! The eligibility-grouping kernel's remaining-file subtraction and byte
//! comparator, checked against the standard library.
//!
//! `groups::uncovered` merges when both lists are strictly increasing and
//! looks each eligible path up otherwise; either way its answer must be
//! `BTreeSet::difference`'s, in eligible order. `groups::cmp_bytes` skips
//! common prefixes in slice comparisons and must agree with `[u8]::cmp`.

use std::collections::BTreeSet;

use proptest::prelude::*;
use waft_verified::groups;

/// What the kernel must return: for each eligible path, whether it is not
/// covered.
fn expected(eligible: &[String], covered: &[String]) -> Vec<bool> {
    let covered: BTreeSet<&str> = covered.iter().map(String::as_str).collect();
    eligible
        .iter()
        .map(|path| !covered.contains(path.as_str()))
        .collect()
}

fn kernel(eligible: &[String], covered: &[String]) -> Vec<bool> {
    let eligible: Vec<&[u8]> = eligible.iter().map(|p| p.as_bytes()).collect();
    let covered: Vec<&[u8]> = covered.iter().map(|p| p.as_bytes()).collect();
    groups::uncovered(&eligible, &covered)
}

fn check(eligible: &[String], covered: &[String]) {
    assert_eq!(
        kernel(eligible, covered),
        expected(eligible, covered),
        "eligible={eligible:?} covered={covered:?}"
    );
}

/// Production's path: both lists from `BTreeSet` iteration, remaining paths
/// collected in eligible order, compared with the base's set difference.
fn check_sets(eligible: &BTreeSet<String>, covered: &BTreeSet<String>) {
    let e: Vec<String> = eligible.iter().cloned().collect();
    let c: Vec<String> = covered.iter().cloned().collect();
    let remaining: Vec<String> = e
        .iter()
        .zip(kernel(&e, &c))
        .filter(|(_, keep)| *keep)
        .map(|(path, _)| path.clone())
        .collect();
    let difference: Vec<String> = eligible.difference(covered).cloned().collect();
    assert_eq!(remaining, difference);
}

fn strings(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|p| (*p).to_string()).collect()
}

fn set(paths: impl IntoIterator<Item = String>) -> BTreeSet<String> {
    paths.into_iter().collect()
}

#[test]
fn empty_inputs() {
    check(&[], &[]);
    check(&strings(&["a"]), &[]);
    check(&[], &strings(&["a"]));
}

#[test]
fn equal_sets_leave_nothing() {
    let all = set((0..200).map(|i| format!("dir/file-{i:04}.env")));
    check_sets(&all, &all);
}

#[test]
fn disjoint_sets_leave_everything() {
    // Interleaved, all covered paths before, and all covered paths after.
    let evens = set((0..200).step_by(2).map(|i| format!("f{i:04}")));
    let odds = set((1..200).step_by(2).map(|i| format!("f{i:04}")));
    check_sets(&evens, &odds);
    let low = set((0..100).map(|i| format!("a/{i:04}")));
    let high = set((0..100).map(|i| format!("b/{i:04}")));
    check_sets(&low, &high);
    check_sets(&high, &low);
}

#[test]
fn overlapping_sets() {
    let eligible = set((0..300).map(|i| format!("p/{i:04}")));
    let covered = set((150..450).map(|i| format!("p/{i:04}")));
    check_sets(&eligible, &covered);
    check_sets(&covered, &eligible);
}

#[test]
fn highly_unequal_sizes() {
    let many = set((0..10_000).map(|i| format!("cfg/{i:06}.env")));
    let one_inside = set(["cfg/004321.env".to_string()]);
    let one_before = set(["aaa".to_string()]);
    let one_after = set(["zzz".to_string()]);
    for one in [&one_inside, &one_before, &one_after] {
        check_sets(&many, one);
        check_sets(one, &many);
    }
}

#[test]
fn long_common_prefixes() {
    // A 512-byte shared prefix, plus paths that are prefixes of one another
    // and paths that differ at every offset around the comparator's chunk
    // boundaries.
    let prefix = "generated/dependency/cache/package/component/".repeat(12)[..512].to_string();
    let eligible = set((0..3_000).map(|i| format!("{prefix}file-{i:08}.env")));
    let covered = set(eligible
        .iter()
        .filter(|path| !path.ends_with("000.env"))
        .cloned());
    check_sets(&eligible, &covered);

    let mut nested = BTreeSet::new();
    for len in 0..80 {
        let stem = "x".repeat(len);
        nested.insert(stem.clone());
        nested.insert(format!("{stem}y"));
        nested.insert(format!("{stem}/"));
    }
    let some = set(nested.iter().step_by(3).cloned());
    check_sets(&nested, &some);
    check_sets(&some, &nested);
}

#[test]
fn unsorted_and_duplicated_inputs_still_give_exact_membership() {
    let shuffled = strings(&["c", "a", "d", "b", "a"]);
    let covered_sorted = strings(&["a", "b"]);
    let covered_unsorted = strings(&["d", "a", "c"]);
    let covered_duplicated = strings(&["a", "a", "c"]);
    check(&shuffled, &covered_sorted);
    check(&shuffled, &covered_unsorted);
    check(&shuffled, &covered_duplicated);
    let sorted = strings(&["a", "b", "c", "d"]);
    check(&sorted, &covered_unsorted);
    check(&sorted, &covered_duplicated);
    check(&strings(&["a", "a", "b"]), &covered_sorted);
}

/// Paths built from a small alphabet, so collisions, shared prefixes and
/// prefix relations are common.
fn path() -> impl Strategy<Value = String> {
    proptest::collection::vec(
        proptest::sample::select(vec!["a", "b", "/", "ab", "a/b"]),
        0..6,
    )
    .prop_map(|parts| parts.concat())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn uncovered_matches_set_difference_on_sets(
        eligible in proptest::collection::btree_set(path(), 0..24),
        covered in proptest::collection::btree_set(path(), 0..24),
    ) {
        check_sets(&eligible, &covered);
    }

    #[test]
    fn uncovered_matches_membership_in_any_order(
        eligible in proptest::collection::vec(path(), 0..24),
        covered in proptest::collection::vec(path(), 0..24),
    ) {
        check(&eligible, &covered);
    }

    #[test]
    fn cmp_bytes_matches_std(
        common in 0usize..80,
        a in proptest::collection::vec(any::<u8>(), 0..24),
        b in proptest::collection::vec(any::<u8>(), 0..24),
    ) {
        let prefix = vec![b'p'; common];
        let a = [prefix.as_slice(), &a].concat();
        let b = [prefix.as_slice(), &b].concat();
        prop_assert_eq!(groups::cmp_bytes(&a, &b), a.cmp(&b));
        prop_assert_eq!(groups::cmp_bytes(&b, &a), b.cmp(&a));
        prop_assert_eq!(groups::cmp_bytes(&a, &a), std::cmp::Ordering::Equal);
    }
}

#[test]
fn cmp_bytes_finds_a_difference_at_every_offset() {
    for len in 0..140 {
        let base = vec![b'm'; len];
        for at in 0..len {
            let mut lower = base.clone();
            lower[at] = b'a';
            let mut higher = base.clone();
            higher[at] = b'z';
            assert_eq!(groups::cmp_bytes(&lower, &base), lower.cmp(&base));
            assert_eq!(groups::cmp_bytes(&higher, &base), higher.cmp(&base));
            assert_eq!(groups::cmp_bytes(&base, &lower), base.cmp(&lower));
        }
        let longer = [base.as_slice(), b"q"].concat();
        assert_eq!(groups::cmp_bytes(&base, &longer), base.cmp(&longer));
        assert_eq!(groups::cmp_bytes(&longer, &base), longer.cmp(&base));
    }
}
