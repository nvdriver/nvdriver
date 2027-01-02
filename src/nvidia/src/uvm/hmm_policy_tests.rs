//! Tests of `hmm_policy` (HMM H4f-3): a file's preferred-location and accessed-by policy on pageable memory.
extern crate std;

use super::hmm_policy::*;
use super::va_space::ProcessorId;
use std::{vec, vec::Vec};

const A: u64 = 0x7f00_0000_0000;
const PAGE: u64 = 0x1000;

fn span(first: u64, pages: u64) -> (u64, u64) {
    (A + first * PAGE, A + (first + pages) * PAGE - 1)
}

#[test]
fn an_address_without_a_policy_has_the_default_one() {
    let p = HmmPolicies::EMPTY;
    let d = p.policy_at(A);
    assert_eq!(d, HmmPolicy::default());
    assert_eq!(d.preferred_location(), None);
    assert_eq!(d.preferred_nid(), -1);
    assert!(!d.is_accessed_by(ProcessorId::Cpu));
    assert!(p.is_empty());
}

#[test]
fn a_preferred_location_covers_its_span_only() {
    let mut p = HmmPolicies::EMPTY;
    let (s, e) = span(1, 3);
    p.set_preferred_location(s, e, Some(ProcessorId::Gpu(2)), -1)
        .unwrap();
    assert_eq!(
        p.policy_at(s).preferred_location(),
        Some(ProcessorId::Gpu(2))
    );
    assert_eq!(
        p.policy_at(e).preferred_location(),
        Some(ProcessorId::Gpu(2))
    );
    assert_eq!(p.policy_at(s - 1).preferred_location(), None);
    assert_eq!(p.policy_at(e + 1).preferred_location(), None);
    assert_eq!(p.len(), 1);
}

/// `uvm_va_policy_preferred_location_equal` compares the node as well.
#[test]
fn the_cpu_with_a_node_is_another_preferred_location() {
    let mut p = HmmPolicies::EMPTY;
    let (s, e) = span(0, 2);
    p.set_preferred_location(s, s + PAGE - 1, Some(ProcessorId::Cpu), 0)
        .unwrap();
    p.set_preferred_location(s + PAGE, e, Some(ProcessorId::Cpu), -1)
        .unwrap();
    assert_eq!(p.policy_at(s).preferred_nid(), 0);
    assert_eq!(p.policy_at(e).preferred_nid(), -1);
    assert_eq!(p.len(), 2);
    // the largest node a caller can name comes back as it was set
    p.set_preferred_location(s, e, Some(ProcessorId::Cpu), i32::MAX)
        .unwrap();
    assert_eq!(p.policy_at(s).preferred_nid(), i32::MAX);
    assert!(p
        .policy_at(s)
        .preferred_equal(Some(ProcessorId::Cpu), i32::MAX));
}

#[test]
fn a_set_inside_a_span_splits_it_and_an_equal_one_merges_it_again() {
    let mut p = HmmPolicies::EMPTY;
    let (s, e) = span(0, 3);
    let (ms, me) = span(1, 1);
    p.set_preferred_location(s, e, Some(ProcessorId::Cpu), -1)
        .unwrap();
    p.set_preferred_location(ms, me, Some(ProcessorId::Gpu(0)), -1)
        .unwrap();
    assert_eq!(p.len(), 3);
    assert_eq!(
        p.policy_at(ms).preferred_location(),
        Some(ProcessorId::Gpu(0))
    );
    assert_eq!(p.policy_at(s).preferred_location(), Some(ProcessorId::Cpu));
    assert_eq!(p.policy_at(e).preferred_location(), Some(ProcessorId::Cpu));
    p.set_preferred_location(ms, me, Some(ProcessorId::Cpu), -1)
        .unwrap();
    assert_eq!(p.len(), 1);
}

#[test]
fn an_unset_back_to_the_default_drops_the_span() {
    let mut p = HmmPolicies::EMPTY;
    let (s, e) = span(0, 4);
    p.set_preferred_location(s, e, Some(ProcessorId::Gpu(1)), -1)
        .unwrap();
    let (ms, me) = span(1, 2);
    p.set_preferred_location(ms, me, None, -1).unwrap();
    assert_eq!(p.len(), 2);
    assert_eq!(p.policy_at(ms).preferred_location(), None);
    p.set_preferred_location(s, e, None, -1).unwrap();
    assert!(p.is_empty());
}

#[test]
fn accessed_by_is_kept_per_processor_and_independent_of_the_preferred_location() {
    let mut p = HmmPolicies::EMPTY;
    let (s, e) = span(0, 2);
    p.set_accessed_by(s, e, ProcessorId::Gpu(3), true).unwrap();
    p.set_accessed_by(s, s + PAGE - 1, ProcessorId::Cpu, true)
        .unwrap();
    p.set_preferred_location(s, e, Some(ProcessorId::Gpu(3)), -1)
        .unwrap();
    let first = p.policy_at(s);
    assert!(first.is_accessed_by(ProcessorId::Gpu(3)));
    assert!(first.is_accessed_by(ProcessorId::Cpu));
    assert!(!first.is_accessed_by(ProcessorId::Gpu(2)));
    assert!(!p.policy_at(e).is_accessed_by(ProcessorId::Cpu));
    p.set_accessed_by(s, e, ProcessorId::Gpu(3), false).unwrap();
    p.set_accessed_by(s, e, ProcessorId::Cpu, false).unwrap();
    assert!(!p.policy_at(s).is_accessed_by(ProcessorId::Gpu(3)));
    assert_eq!(
        p.policy_at(s).preferred_location(),
        Some(ProcessorId::Gpu(3))
    );
    assert_eq!(p.len(), 1);
}

/// A set over spans and holes covers all of it.
#[test]
fn a_set_fills_the_holes_between_spans() {
    let mut p = HmmPolicies::EMPTY;
    p.set_preferred_location(A, A + PAGE - 1, Some(ProcessorId::Cpu), -1)
        .unwrap();
    p.set_preferred_location(A + 4 * PAGE, A + 5 * PAGE - 1, Some(ProcessorId::Cpu), -1)
        .unwrap();
    let (s, e) = span(0, 6);
    p.set_accessed_by(s, e, ProcessorId::Gpu(0), true).unwrap();
    for page in 0..6 {
        assert!(
            p.policy_at(A + page * PAGE)
                .is_accessed_by(ProcessorId::Gpu(0)),
            "page {page}"
        );
    }
    assert_eq!(p.policy_at(A + 2 * PAGE).preferred_location(), None);
    assert_eq!(
        p.policy_at(A + 4 * PAGE).preferred_location(),
        Some(ProcessorId::Cpu)
    );
}

/// `uvm_va_policy_clear` from an unmap or clear invalidation: what stays mapped keeps its policy.
#[test]
fn an_unmap_clears_its_range_only() {
    let mut p = HmmPolicies::EMPTY;
    let (s, e) = span(0, 4);
    p.set_preferred_location(s, e, Some(ProcessorId::Gpu(0)), -1)
        .unwrap();
    let (ms, me) = span(1, 2);
    p.clear(ms, me);
    assert_eq!(
        p.policy_at(s).preferred_location(),
        Some(ProcessorId::Gpu(0))
    );
    assert_eq!(
        p.policy_at(e).preferred_location(),
        Some(ProcessorId::Gpu(0))
    );
    assert_eq!(p.policy_at(ms).preferred_location(), None);
    assert_eq!(p.policy_at(me).preferred_location(), None);
    assert_eq!(p.len(), 2);
    // `unmap_vmas` invalidates [0, ULONG_MAX]
    p.clear(0, u64::MAX);
    assert!(p.is_empty());
}

fn fill(p: &mut HmmPolicies) {
    for i in 0..POLICY_SPANS as u64 {
        let (s, e) = span(2 * i, 1);
        p.set_preferred_location(s, e, Some(ProcessorId::Cpu), -1)
            .unwrap();
    }
    assert_eq!(p.len(), POLICY_SPANS);
}

/// A set that needs a span more than the table has changes nothing (stock's `NV_ERR_NO_MEMORY`); one that needs none
/// still goes through.
#[test]
fn a_full_table_refuses_a_set_that_needs_a_span() {
    let mut p = HmmPolicies::EMPTY;
    fill(&mut p);
    let (hs, he) = span(1, 1);
    assert_eq!(
        p.set_preferred_location(hs, he, Some(ProcessorId::Gpu(0)), -1),
        Err(PolicyFull)
    );
    assert_eq!(p.policy_at(hs).preferred_location(), None);
    assert_eq!(p.len(), POLICY_SPANS);
    // changing a whole span takes nothing
    let (s, e) = span(0, 1);
    p.set_preferred_location(s, e, Some(ProcessorId::Gpu(0)), -1)
        .unwrap();
    assert_eq!(
        p.policy_at(s).preferred_location(),
        Some(ProcessorId::Gpu(0))
    );
    // the spans are counted before equal neighbours merge: a hole between two equal spans is refused too
    let (s3, e3) = span(3, 1);
    assert_eq!(
        p.set_preferred_location(s3, e3, Some(ProcessorId::Cpu), -1),
        Err(PolicyFull)
    );
}

/// Advice taken away needs no span for the holes, which have none before and after, nor for what is left of a span that
/// loses one end: only a span cut in its middle needs one more.
#[test]
fn a_full_table_takes_advice_away() {
    let mut p = HmmPolicies::EMPTY;
    for i in 0..POLICY_SPANS as u64 {
        let (s, e) = span(4 * i, 3);
        p.set_preferred_location(s, e, Some(ProcessorId::Cpu), -1)
            .unwrap();
    }
    let full = p;
    let (ms, me) = span(1, 1);
    assert_eq!(
        p.set_preferred_location(ms, me, None, -1),
        Err(PolicyFull),
        "two spans instead of one"
    );
    assert_eq!(p.policy_at(ms).preferred_location(), Some(ProcessorId::Cpu));
    // the tail of the first span, the whole second one and the head of the third
    let (s, e) = span(1, 8);
    p.set_preferred_location(s, e, None, -1).unwrap();
    assert_eq!(p.len(), POLICY_SPANS - 1);
    assert_eq!(p.policy_at(A).preferred_location(), Some(ProcessorId::Cpu));
    assert_eq!(p.policy_at(s), HmmPolicy::default());
    assert_eq!(p.policy_at(e), HmmPolicy::default());
    assert_eq!(
        p.policy_at(e + 1).preferred_location(),
        Some(ProcessorId::Cpu)
    );
    // everything, the holes between the spans included
    p = full;
    let (s, e) = span(0, 4 * POLICY_SPANS as u64);
    p.set_accessed_by(s, e, GPU, false).unwrap();
    assert_eq!(p.len(), POLICY_SPANS);
    p.set_preferred_location(s, e, None, -1).unwrap();
    assert!(p.is_empty());
}

/// An unset takes a span only where it splits one at an end: over the gaps between full spans it needs none, so it
/// succeeds on a full table (stock's unset allocates nothing), where a set over the same gaps is refused.
#[test]
fn an_unset_across_gaps_fits_a_full_table() {
    let mut p = HmmPolicies::EMPTY;
    fill(&mut p);
    let (s, e) = span(0, 2 * POLICY_SPANS as u64 - 1);
    assert_eq!(
        p.set_preferred_location(s, e, Some(ProcessorId::Gpu(0)), -1),
        Err(PolicyFull)
    );
    p.set_preferred_location(s, e, None, -1).unwrap();
    assert!(p.is_empty());
}

/// Random sets, removals and unmaps against a plain policy per page; a refused one changes nothing.
#[test]
fn the_spans_agree_with_a_policy_per_page() {
    const PAGES: u64 = 300;
    const PROCESSORS: [ProcessorId; 3] = [ProcessorId::Cpu, GPU, OTHER];
    type Model = (Option<ProcessorId>, [bool; 3]);
    let mut p = HmmPolicies::EMPTY;
    let mut model: Vec<Model> = vec![(None, [false; 3]); PAGES as usize];
    let mut seed = 0x1234_5678u64;
    let mut next = |n: u64| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) % n
    };
    let mut refused = 0;
    for _ in 0..3000 {
        let first = next(PAGES);
        let pages = 1 + next(6).min(PAGES - first - 1);
        let (s, e) = span(first, pages);
        let who = next(3) as usize;
        let mut wanted = model.clone();
        let touched = &mut wanted[first as usize..(first + pages) as usize];
        let done = match next(8) {
            0..=2 => {
                touched.iter_mut().for_each(|m| m.0 = Some(PROCESSORS[who]));
                p.set_preferred_location(s, e, Some(PROCESSORS[who]), -1)
            }
            3 => {
                touched.iter_mut().for_each(|m| m.0 = None);
                p.set_preferred_location(s, e, None, -1)
            }
            4 | 5 => {
                touched.iter_mut().for_each(|m| m.1[who] = true);
                p.set_accessed_by(s, e, PROCESSORS[who], true)
            }
            6 => {
                touched.iter_mut().for_each(|m| m.1[who] = false);
                p.set_accessed_by(s, e, PROCESSORS[who], false)
            }
            // an unmap may drop more than its range only when the table is full
            _ if p.len() < POLICY_SPANS => {
                touched.fill((None, [false; 3]));
                p.clear(s, e);
                Ok(())
            }
            _ => continue,
        };
        match done {
            Ok(()) => model = wanted,
            Err(PolicyFull) => refused += 1,
        }
        for (i, m) in model.iter().enumerate() {
            let at = p.policy_at(A + i as u64 * PAGE);
            assert_eq!(at.preferred_location(), m.0);
            assert_eq!(PROCESSORS.map(|who| at.is_accessed_by(who)), m.1);
        }
    }
    assert!(refused > 0, "the table was full at times");
}

/// With no span free, an unmap that would split a span drops the span's part past the unmapped range as well.
#[test]
fn an_unmap_never_fails_on_a_full_table() {
    let mut p = HmmPolicies::EMPTY;
    for i in 0..POLICY_SPANS as u64 {
        let (s, e) = span(4 * i, 3);
        p.set_preferred_location(s, e, Some(ProcessorId::Cpu), -1)
            .unwrap();
    }
    let (ms, me) = span(1, 1);
    p.clear(ms, me);
    assert_eq!(p.policy_at(A).preferred_location(), Some(ProcessorId::Cpu));
    assert_eq!(p.policy_at(ms).preferred_location(), None);
    assert_eq!(p.policy_at(A + 2 * PAGE).preferred_location(), None);
    assert_eq!(
        p.policy_at(A + 4 * PAGE).preferred_location(),
        Some(ProcessorId::Cpu)
    );
}

/// The policy of one page set through the table, as the fault path reads it.
fn policy(preferred: Option<ProcessorId>, accessed_by: &[ProcessorId]) -> HmmPolicy {
    let mut p = HmmPolicies::EMPTY;
    let (s, e) = span(0, 1);
    if preferred.is_some() {
        p.set_preferred_location(s, e, preferred, -1).unwrap();
    }
    for &q in accessed_by {
        p.set_accessed_by(s, e, q, true).unwrap();
    }
    p.policy_at(s)
}

const GPU: ProcessorId = ProcessorId::Gpu(1);
const OTHER: ProcessorId = ProcessorId::Gpu(4);
const ALL: [Resident; 4] = [
    Resident::Nowhere,
    Resident::Cpu,
    Resident::Faulting,
    Resident::OtherGpu,
];

#[test]
fn without_a_policy_the_faulting_gpu_gets_the_page() {
    for r in ALL {
        assert_eq!(
            select_residency(&HmmPolicy::default(), GPU, r),
            Placement::Faulting,
            "{r:?}"
        );
    }
}

#[test]
fn the_faulting_gpu_as_preferred_location_always_gets_the_page() {
    let p = policy(Some(GPU), &[GPU, ProcessorId::Cpu]);
    for r in ALL {
        assert_eq!(select_residency(&p, GPU, r), Placement::Faulting, "{r:?}");
    }
}

#[test]
fn a_preferred_cpu_keeps_the_page_in_system_memory_unless_it_is_on_the_faulting_gpu() {
    let p = policy(Some(ProcessorId::Cpu), &[]);
    assert_eq!(select_residency(&p, GPU, Resident::Nowhere), Placement::Cpu);
    assert_eq!(select_residency(&p, GPU, Resident::Cpu), Placement::Cpu);
    assert_eq!(
        select_residency(&p, GPU, Resident::OtherGpu),
        Placement::Cpu
    );
    assert_eq!(
        select_residency(&p, GPU, Resident::Faulting),
        Placement::Faulting
    );
}

#[test]
fn accessed_by_keeps_a_page_where_the_va_space_knows_it_in_system_memory() {
    let p = policy(None, &[GPU]);
    assert_eq!(select_residency(&p, GPU, Resident::Cpu), Placement::Cpu);
    // resident nowhere: accessed_by is not read, the faulting GPU gets it
    assert_eq!(
        select_residency(&p, GPU, Resident::Nowhere),
        Placement::Faulting
    );
    // another GPU's memory is not accessible without peer access
    assert_eq!(
        select_residency(&p, GPU, Resident::OtherGpu),
        Placement::Faulting
    );
    // another processor in accessed_by does not keep the page from the faulting GPU
    let q = policy(None, &[OTHER, ProcessorId::Cpu]);
    assert_eq!(
        select_residency(&q, GPU, Resident::Cpu),
        Placement::Faulting
    );
}

#[test]
fn another_gpu_as_preferred_location_is_out_of_reach_and_the_faulting_gpu_gets_the_page() {
    let p = policy(Some(OTHER), &[]);
    for r in ALL {
        assert_eq!(select_residency(&p, GPU, r), Placement::Faulting, "{r:?}");
    }
    // with the faulting GPU in accessed_by, a page known in system memory stays there
    let q = policy(Some(OTHER), &[GPU]);
    assert_eq!(select_residency(&q, GPU, Resident::Cpu), Placement::Cpu);
}

fn changes(p: &HmmPolicies, first: u64, pages: u64, location: ProcessorId) -> Vec<(u64, u64)> {
    let (s, e) = span(first, pages);
    let mut out = [[0u64; 2]; PREFERRED_CHANGES];
    let n = p.preferred_changes(s, e, location, -1, &mut out);
    out[..n].iter().map(|r| (r[0], r[1])).collect()
}

#[test]
fn without_a_policy_the_whole_range_changes() {
    assert_eq!(changes(&HmmPolicies::EMPTY, 0, 4, GPU), vec![span(0, 4)]);
}

#[test]
fn only_the_parts_not_already_preferring_the_location_change() {
    let mut p = HmmPolicies::EMPTY;
    let (s, e) = span(2, 2);
    p.set_preferred_location(s, e, Some(GPU), -1).unwrap();
    let (s, e) = span(6, 1);
    p.set_preferred_location(s, e, Some(OTHER), -1).unwrap();
    // pages 0-1 have none, 2-3 the GPU, 4-5 none, 6 another GPU, 7 none
    assert_eq!(changes(&p, 0, 8, GPU), vec![span(0, 2), span(4, 4)]);
    // a range inside the span that already prefers it: nothing
    assert_eq!(changes(&p, 2, 2, GPU), vec![]);
    // a range starting inside it
    assert_eq!(changes(&p, 3, 3, GPU), vec![span(4, 2)]);
}

#[test]
fn adjacent_spans_with_the_location_leave_no_gap() {
    let mut p = HmmPolicies::EMPTY;
    let (s, e) = span(0, 4);
    p.set_preferred_location(s, e, Some(GPU), -1).unwrap();
    // accessed-by on half of it splits the span in two with the same preferred location
    let (s, e) = span(2, 2);
    p.set_accessed_by(s, e, ProcessorId::Cpu, true).unwrap();
    assert_eq!(changes(&p, 0, 5, GPU), vec![span(4, 1)]);
}

#[test]
fn the_cpu_as_location_compares_its_node() {
    let mut p = HmmPolicies::EMPTY;
    let (s, e) = span(0, 2);
    p.set_preferred_location(s, e, Some(ProcessorId::Cpu), 1)
        .unwrap();
    let mut out = [[0u64; 2]; PREFERRED_CHANGES];
    assert_eq!(p.preferred_changes(s, e, ProcessorId::Cpu, 1, &mut out), 0);
    assert_eq!(p.preferred_changes(s, e, ProcessorId::Cpu, -1, &mut out), 1);
    assert_eq!(out[0], [s, e]);
}

#[test]
fn a_full_table_gives_one_range_more_than_its_spans() {
    let mut p = HmmPolicies::EMPTY;
    fill(&mut p);
    // every other page prefers the CPU: the pages between them, and after the last, change
    let r = changes(&p, 0, 2 * POLICY_SPANS as u64, ProcessorId::Cpu);
    assert_eq!(r.len(), POLICY_SPANS);
    let r = changes(&p, 0, 2 * POLICY_SPANS as u64, GPU);
    assert_eq!(r, vec![span(0, 2 * POLICY_SPANS as u64)]);
    // a range that starts before the first span and ends after the last: as many gaps as spans, plus one
    let mut out = [[0u64; 2]; PREFERRED_CHANGES];
    let n = p.preferred_changes(
        A - PAGE,
        A + 2 * POLICY_SPANS as u64 * PAGE,
        ProcessorId::Cpu,
        -1,
        &mut out,
    );
    assert_eq!(n, PREFERRED_CHANGES);
    assert_eq!(out[0], [A - PAGE, A - 1]);
}

fn mapped_by(out: &[[u64; 3]], n: usize) -> Vec<(u64, u64, u64)> {
    let mut v: Vec<_> = out[..n].iter().map(|r| (r[0], r[1], r[2])).collect();
    v.sort();
    v
}

#[test]
fn an_old_preferred_gpu_in_its_own_accessed_by_is_mapped_where_the_location_changes() {
    let mut p = HmmPolicies::EMPTY;
    let (s, e) = span(0, 4);
    p.set_preferred_location(s, e, Some(GPU), -1).unwrap();
    p.set_accessed_by(s, e, GPU, true).unwrap();
    // preferring GPU without being accessed by it: nothing
    let (s2, e2) = span(8, 2);
    p.set_preferred_location(s2, e2, Some(OTHER), -1).unwrap();
    let mut out = [[0u64; 3]; POLICY_SPANS];
    let (qs, qe) = span(2, 8);
    let n = p.preferred_accessed_by(qs, qe, Some(ProcessorId::Cpu), -1, &mut out);
    let (a, b) = span(2, 2);
    assert_eq!(
        mapped_by(&out, n),
        vec![(a, b, processor_code(Some(GPU)) as u64)]
    );
    // the unset changes it too
    let n = p.preferred_accessed_by(qs, qe, None, 0, &mut out);
    assert_eq!(
        mapped_by(&out, n),
        vec![(a, b, processor_code(Some(GPU)) as u64)]
    );
}

#[test]
fn a_preferred_location_that_stays_maps_nothing() {
    let mut p = HmmPolicies::EMPTY;
    let (s, e) = span(0, 4);
    p.set_preferred_location(s, e, Some(GPU), -1).unwrap();
    p.set_accessed_by(s, e, GPU, true).unwrap();
    let mut out = [[0u64; 3]; POLICY_SPANS];
    assert_eq!(p.preferred_accessed_by(s, e, Some(GPU), 3, &mut out), 0);
}

#[test]
fn a_cpu_preferred_location_in_its_own_accessed_by_is_left_out() {
    let mut p = HmmPolicies::EMPTY;
    let (s, e) = span(0, 4);
    p.set_preferred_location(s, e, Some(ProcessorId::Cpu), -1)
        .unwrap();
    p.set_accessed_by(s, e, ProcessorId::Cpu, true).unwrap();
    let mut out = [[0u64; 3]; POLICY_SPANS];
    assert_eq!(p.preferred_accessed_by(s, e, Some(GPU), -1, &mut out), 0);
}

#[test]
fn after_a_migration_the_accessed_by_gpus_are_mapped_but_not_a_preferred_one() {
    let mut p = HmmPolicies::EMPTY;
    let (s, e) = span(0, 4);
    p.set_accessed_by(s, e, GPU, true).unwrap();
    p.set_accessed_by(s, e, OTHER, true).unwrap();
    p.set_accessed_by(s, e, ProcessorId::Cpu, true).unwrap();
    let (s2, e2) = span(2, 2);
    p.set_preferred_location(s2, e2, Some(GPU), -1).unwrap();
    let mut out = [[0u64; 3]; POLICY_SPANS];
    let (qs, qe) = span(1, 8);
    let n = p.accessed_by_gpus(qs, qe, &mut out);
    let (a, b) = span(1, 1);
    let (c, d) = span(2, 2);
    assert_eq!(
        mapped_by(&out, n),
        vec![(a, b, 1 << 1 | 1 << 4), (c, d, 1 << 4)]
    );
}

#[test]
fn spans_without_an_accessed_by_gpu_map_nothing_after_a_migration() {
    let mut p = HmmPolicies::EMPTY;
    let (s, e) = span(0, 4);
    p.set_preferred_location(s, e, Some(GPU), -1).unwrap();
    p.set_accessed_by(s, e, GPU, true).unwrap();
    p.set_accessed_by(s, e, ProcessorId::Cpu, true).unwrap();
    let mut out = [[0u64; 3]; POLICY_SPANS];
    assert_eq!(p.accessed_by_gpus(s, e, &mut out), 0);
}

/// `hmm_va_block_unregister_gpu`: the GPU goes from the preferred location and the accessed-by set of every span, and
/// nothing else changes.
#[test]
fn an_unregistered_gpu_leaves_the_policy() {
    let mut p = HmmPolicies::EMPTY;
    let ProcessorId::Gpu(gone) = GPU else {
        unreachable!()
    };
    let (s, e) = span(0, 2);
    p.set_preferred_location(s, e, Some(GPU), -1).unwrap();
    let (s2, e2) = span(4, 2);
    p.set_preferred_location(s2, e2, Some(OTHER), -1).unwrap();
    p.set_accessed_by(s2, e2, GPU, true).unwrap();
    p.set_accessed_by(s2, e2, OTHER, true).unwrap();
    let (s3, e3) = span(8, 2);
    p.set_preferred_location(s3, e3, Some(ProcessorId::Cpu), 1)
        .unwrap();
    p.forget_gpu(gone);
    assert_eq!(p.policy_at(s), HmmPolicy::default());
    let kept = p.policy_at(s2);
    assert_eq!(kept.preferred_location(), Some(OTHER));
    assert!(kept.is_accessed_by(OTHER) && !kept.is_accessed_by(GPU));
    assert_eq!(p.policy_at(s3).preferred_nid(), 1);
    assert_eq!(p.len(), 2);
}
