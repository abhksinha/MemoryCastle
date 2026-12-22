use memorycastle::graph_math::*;
use std::collections::HashMap;

fn me(id: u64, src: u32, dst: u32, kind: &str, evidence: &str, span: &str, weight: f64) -> MultiEdge {
    MultiEdge {
        id,
        src,
        dst,
        kind: kind.to_string(),
        evidence: evidence.to_string(),
        span: span.to_string(),
        weight,
        confidence: 1.0,
    }
}

#[test]
fn p0_1_quotient_preserves_parallel_reciprocal_self_loop_and_hub_blind_bridge() {
    // Community 0: 0=worker (hub), 1=helper
    // Community 1: 2=ledger (hub), 3=service
    // Community 2: 4=singleton
    let comms = vec![0, 0, 1, 1, 2];
    let degs = vec![10, 1, 10, 1, 0];
    let edges = vec![
        // Helper -> Ledger (3 parallel call sites)
        me(1, 1, 2, "calls", "syntax_derived", "a.rs:10", 1.0),
        me(2, 1, 2, "calls", "syntax_derived", "a.rs:11", 1.0),
        me(3, 1, 2, "calls", "syntax_derived", "a.rs:12", 1.0),
        // Duplicate extraction of exact same evidence (must be deduplicated!)
        me(4, 1, 2, "calls", "syntax_derived", "a.rs:12", 1.0),
        // Reciprocal: Service -> Worker (1 call)
        me(5, 3, 0, "calls", "syntax_derived", "b.rs:20", 0.8),
        // Self-loop inside Community 0
        me(6, 0, 0, "calls", "syntax_derived", "a.rs:5", 0.5),
        // Non-hub bridge: Helper -> Service (concealed by hub filter!)
        me(7, 1, 3, "calls", "syntax_derived", "a.rs:30", 1.0),
        // Mention edge (must be excluded from Execution projection!)
        me(8, 0, 4, "mentions", "mention", "a.rs:40", 0.05),
    ];

    let q_exec = build_quotient(&comms, &edges, Projection::Execution);
    assert!(q_exec.check_conservation(1e-9));
    assert_eq!(q_exec.duplicate_edges_dropped, 1);
    assert_eq!(q_exec.eligible_edges, 6);
    assert_eq!(q_exec.internal_edges, 1);
    assert_eq!(q_exec.external_edges, 5);
    assert_eq!(q_exec.distinct_directed_pairs, 2); // 0->1 and 1->0
    assert_eq!(q_exec.distinct_unordered_pairs, 1); // {0, 1}

    let b_01 = q_exec.buckets.iter().find(|b| b.src_comm == 0 && b.dst_comm == 1).unwrap();
    let b_10 = q_exec.buckets.iter().find(|b| b.src_comm == 1 && b.dst_comm == 0).unwrap();
    assert_eq!(b_01.count, 4); // 3 helper->ledger + 1 helper->service
    assert_eq!(b_10.count, 1); // 1 service->worker
    assert!(!q_exec.buckets.iter().any(|b| b.kind == "mentions"));

    // Hub filter conceals pair {0, 1} completely (0/1 kept), while quotient preserves 100%!
    let (all_pairs, hub_kept) = hub_filter_coverage(&comms, &degs, &edges, Projection::Execution);
    assert_eq!(all_pairs, 1);
    assert_eq!(hub_kept, 0);
}

#[test]
fn p0_2_projections_strictly_separate_mentions_and_execution() {
    assert!(!Projection::Execution.allows("mentions", "mention"));
    assert!(!Projection::Execution.allows("imports", "import"));
    assert!(!Projection::Execution.allows("in", "containment"));
    assert!(!Projection::Execution.allows("calls", "journal_only"));
    assert!(Projection::Execution.allows("calls", "compiler_resolved"));
    assert!(Projection::Execution.allows("calls", "syntax_derived"));
    assert!(Projection::Discovery.allows("mentions", "mention"));
    assert!(Projection::Discovery.prior_weight("calls", "compiler_resolved") > Projection::Discovery.prior_weight("mentions", "mention"));
    assert!(saturate_log(10.0) > saturate_log(1.0) && saturate_log(10.0) < 10.0);
}

#[test]
fn p0_3_cpm_discovers_two_cliques_deterministically_and_jaccard_matches() {
    // Clique A: {0, 1, 2}, Clique B: {3, 4, 5}, single weak bridge (2, 3)
    let edges = vec![
        (0, 1, 2.0), (1, 2, 2.0), (0, 2, 2.0),
        (3, 4, 2.0), (4, 5, 2.0), (3, 5, 2.0),
        (2, 3, 0.2),
    ];
    let (c1, s1) = detect_communities_cpm(6, &edges, 0.5, 42, 20);
    let (c2, s2) = detect_communities_cpm(6, &edges, 0.5, 42, 20);
    assert_eq!(c1, c2);
    assert!((s1 - s2).abs() < 1e-12);
    assert_eq!(c1[0], c1[1]);
    assert_eq!(c1[1], c1[2]);
    assert_eq!(c1[3], c1[4]);
    assert_eq!(c1[4], c1[5]);
    assert_ne!(c1[0], c1[3]);

    let matches = match_communities_jaccard(&c1, &c2);
    assert_eq!(matches.len(), 2);
    assert!(matches.iter().all(|m| (m.jaccard - 1.0).abs() < 1e-12));

    let labels = distinctive_labels(&[("new", 50), ("store", 40), ("ensure_registered", 5), ("fanout_worker", 8)], 2);
    assert_eq!(labels, vec!["fanout_worker", "ensure_registered"]);
}

#[test]
fn p1_2_ppr_push_matches_exact_power_iteration_with_dangling_node() {
    let nodes = vec![0, 1, 2, 3];
    let mut adj: HashMap<u32, Vec<(u32, f64)>> = HashMap::new();
    adj.insert(0, vec![(1, 1.0), (2, 1.0)]);
    adj.insert(1, vec![(2, 1.0)]);
    adj.insert(2, vec![(3, 1.0)]);
    // Node 3 is dangling (mass returns to seed 0).

    let exact = ppr_exact(&nodes, &adj, &[(0, 1.0)], 0.85, 100);
    let approx = ppr_push(&adj, &[(0, 1.0)], 0.85, 1e-7, 10_000);
    assert_eq!(approx.stopped_reason, "converged");
    for &u in &nodes {
        let e = exact.get(&u).copied().unwrap_or(0.0);
        let a = approx.scores.get(&u).copied().unwrap_or(0.0);
        assert!((e - a).abs() < 1e-4, "node {u}: exact={e:.6} approx={a:.6}");
    }
}

#[test]
fn p1_3_budgeted_coverage_reserves_mandatory_and_dedups_citations() {
    let weights = vec![3.0, 2.0, 1.0];
    let facts = vec![
        FactCandidate { id: "inv".into(), tokens: 10, mandatory: true, citation: "D1".into(), citation_tokens: 4, coverage: vec![1.0, 0.0, 0.0] },
        FactCandidate { id: "test".into(), tokens: 6, mandatory: false, citation: "D1".into(), citation_tokens: 4, coverage: vec![0.0, 1.0, 0.0] },
        FactCandidate { id: "extra".into(), tokens: 12, mandatory: false, citation: "D2".into(), citation_tokens: 5, coverage: vec![0.0, 0.5, 1.0] },
        FactCandidate { id: "dup".into(), tokens: 5, mandatory: false, citation: "D3".into(), citation_tokens: 4, coverage: vec![1.0, 0.0, 0.0] },
    ];
    let (g_sel, g_cost, g_u) = select_budgeted_coverage(&weights, &facts, 22);
    let (e_sel, _e_cost, e_u) = select_exhaustive_coverage(&weights, &facts, 22);
    assert!(g_sel.contains(&0), "mandatory invariant must be included");
    assert!(g_sel.contains(&1), "shared-citation test must be chosen");
    assert_eq!(g_cost, 20, "shared citation D1 counted only once: 10 + 4 + 6");
    assert!((g_u - e_u).abs() < 1e-9, "greedy={g_sel:?} ({g_u}) vs exhaustive={e_sel:?} ({e_u})");
}

fn assert_buckets_eq(
    actual: &std::collections::BTreeMap<BucketKey, (usize, f64)>,
    expected: &std::collections::BTreeMap<BucketKey, (usize, f64)>,
) {
    assert_eq!(actual.len(), expected.len(), "bucket count mismatch: actual={actual:?} expected={expected:?}");
    for (k, &(ac, aw)) in actual {
        let &(ec, ew) = expected.get(k).unwrap_or_else(|| panic!("missing bucket {k:?}"));
        assert_eq!(ac, ec, "count mismatch for bucket {k:?}");
        assert!((aw - ew).abs() <= 1e-9, "weight mismatch for bucket {k:?}: actual={aw} expected={ew}");
    }
}

#[test]
fn p1_4_delta_quotient_matches_clean_rebuild_across_all_edit_kinds() {
    let initial = vec![
        me(1, 0, 1, "calls", "syntax_derived", "f:1", 1.0),
        me(2, 1, 2, "calls", "syntax_derived", "f:2", 0.8),
        me(3, 2, 2, "calls", "syntax_derived", "f:3", 0.5),
    ];
    let mut dq = DeltaQuotient::new(vec![0, 0, 1], initial, Projection::Execution);
    assert_buckets_eq(&dq.snapshot(), &dq.clean_rebuild());

    // Add edge + parallel edge
    dq.add_edge(me(4, 0, 2, "calls", "syntax_derived", "f:4", 1.2));
    dq.add_edge(me(5, 0, 2, "calls", "syntax_derived", "f:5", 0.7));
    assert_buckets_eq(&dq.snapshot(), &dq.clean_rebuild());

    // Replace edge weight
    dq.add_edge(me(4, 0, 2, "calls", "syntax_derived", "f:4", 2.0));
    assert_buckets_eq(&dq.snapshot(), &dq.clean_rebuild());

    // Move node 1 to community 1 (incident to edges 1 and 2)
    dq.move_node_community(1, 1);
    assert_buckets_eq(&dq.snapshot(), &dq.clean_rebuild());

    // Move node 2 (self-loop + double-moved edge 2!) to community 2
    dq.move_node_community(2, 2);
    assert_buckets_eq(&dq.snapshot(), &dq.clean_rebuild());

    // Remove edge
    dq.remove_edge(2);
    assert_buckets_eq(&dq.snapshot(), &dq.clean_rebuild());
}
