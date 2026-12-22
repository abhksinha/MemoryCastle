use memorycastle::adaptive::{
    self, build_shared_transfer_table, fit_rerank_weights, get_transfer_consent,
    pairwise_objective, record_feedback, retract_feedback, rebuild_derived_feedback,
    select_lambda, set_transfer_consent, smoothed_pmi_weight, HelpfulPair, Outcome, QueryLoRA,
    SparseAssocTable, TransferConsent, STATIC_RERANK_W0, TRANSFER_MIN_PROJECTS,
};
use memorycastle::db;
use rusqlite::params;
use std::collections::BTreeSet;

fn mem_db() -> rusqlite::Connection {
    let conn = db::open_memory().expect("open_memory");
    adaptive::ensure_schema(&conn).expect("ensure_schema");
    conn
}

fn seed_project_and_note(conn: &rusqlite::Connection, pid: i64, name: &str, path: &str, saved_at: i64) -> i64 {
    conn.execute(
        "INSERT OR IGNORE INTO projects(id, name, paths, added_at) VALUES (?1, ?2, '[]', ?3)",
        params![pid, name, saved_at],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO notes(project_id, path, title, content, content_hash, source, saved_at) VALUES (?1, ?2, 't', '# t\n\n## Decision\nd', zeroblob(32), 'journal', ?3)",
        params![pid, path, saved_at],
    )
    .unwrap();
    conn.last_insert_rowid()
}

#[test]
fn sec3_feedback_dedup_correction_retraction_and_isolation() {
    let conn = mem_db();
    let n1 = seed_project_and_note(&conn, 1, "proj-a", "memorycastle/journal/a.md", 100);
    let n2 = seed_project_and_note(&conn, 2, "proj-b", "memorycastle/journal/b.md", 100);

    // Cross-project write is rejected.
    assert!(record_feedback(&conn, 1, "s1", "why crash", n2, Outcome::Helpful, None, 101, false).is_err());

    // Synthetic/eval feedback is skipped.
    assert!(!record_feedback(&conn, 1, "s1", "why crash", n1, Outcome::Helpful, None, 101, true).unwrap());
    assert_eq!(adaptive::distinct_confirmed_intents(&conn, 1).unwrap(), 0);

    // Deduplicate & correction replaces previous vote.
    assert!(record_feedback(&conn, 1, "s1", "Why   Crash", n1, Outcome::Helpful, None, 101, false).unwrap());
    assert!(record_feedback(&conn, 1, "s1", "why crash", n1, Outcome::Incorrect, None, 102, false).unwrap());
    let rows = adaptive::active_feedback(&conn, 1).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].outcome, Outcome::Incorrect);

    // Simultaneous agent sessions are kept separate.
    assert!(record_feedback(&conn, 1, "s2", "why crash", n1, Outcome::Helpful, None, 103, false).unwrap());
    assert_eq!(adaptive::active_feedback(&conn, 1).unwrap().len(), 2);
    assert_eq!(adaptive::distinct_confirmed_intents(&conn, 1).unwrap(), 1);

    // Project isolation: project 2 stays empty.
    assert!(adaptive::active_feedback(&conn, 2).unwrap().is_empty());

    // Retraction removes from active view.
    assert!(retract_feedback(&conn, 1, "s1", "why crash", n1, 100).unwrap());
    assert_eq!(adaptive::active_feedback(&conn, 1).unwrap().len(), 1);

    // Rebuild retracts stale revision after note edit.
    conn.execute("UPDATE notes SET saved_at = 200 WHERE id = ?1", [n1]).unwrap();
    let retracted = rebuild_derived_feedback(&conn, 1).unwrap();
    assert_eq!(retracted, 1);
    assert!(adaptive::active_feedback(&conn, 1).unwrap().is_empty());
}

#[test]
fn sec4_sparse_assoc_formula_threshold_negation_and_cap() {
    assert!((smoothed_pmi_weight(10, 4, 4, 4) - (4.0 / 9.0) * (40.0f64 / 16.0).ln()).abs() < 1e-12);
    assert_eq!(smoothed_pmi_weight(10, 5, 5, 2), 0.0); // c*N < a*b

    // Only 2 sessions -> filtered out (min_sessions = 3).
    let two_sess = vec![
        HelpfulPair { session: "s1".into(), query: "restart loop".into(), note_title_and_decision: "duplicate delivery ack".into() },
        HelpfulPair { session: "s2".into(), query: "restart loop".into(), note_title_and_decision: "duplicate delivery ack".into() },
    ];
    let t_empty = SparseAssocTable::build(1, &two_sess, 3, 8);
    assert!(t_empty.neighbors.is_empty());

    // 4 distinct sessions -> retained, capped at 2 expansions, negation respected.
    let four_sess: Vec<HelpfulPair> = (1..=4)
        .map(|i| HelpfulPair {
            session: format!("s{i}"),
            query: "restart src/job.rs SK-SECRET1234".into(),
            note_title_and_decision: "duplicate delivery acknowledgement persisted".into(),
        })
        .chain((5..=10).map(|i| HelpfulPair {
            session: format!("s{i}"),
            query: "other unrelated topic".into(),
            note_title_and_decision: "unrelated note content".into(),
        }))
        .collect();
    let tbl = SparseAssocTable::build(1, &four_sess, 3, 8);
    // Paths and secret-like tokens never enter the table.
    assert!(!tbl.neighbors.contains_key("src/job.rs"));
    let exp = tbl.expand_query("restart job", 2);
    assert!(!exp.is_empty() && exp.len() <= 2);
    // Negated query term is NOT expanded.
    assert!(tbl.expand_query("not restart job", 2).is_empty());

    // Boilerplate term appearing in >60% of examples is suppressed automatically.
    let noisy: Vec<HelpfulPair> = (1..=8)
        .map(|i| HelpfulPair {
            session: format!("b{i}"),
            query: if i <= 3 { "first titlesec issue".into() } else { "first other question".into() },
            note_title_and_decision: if i <= 3 { "fancyhdr session rule".into() } else { "generic session rule".into() },
        })
        .collect();
    let tbl_clean = SparseAssocTable::build(1, &noisy, 3, 8);
    assert!(!tbl_clean.neighbors.contains_key("first"), "boilerplate query term >60% DF must be suppressed");
    let ts_exp = tbl_clean.expand_query("titlesec", 2);
    assert!(ts_exp.iter().any(|n| n.term == "fancyhdr"), "domain synonym should survive DF filter");
    assert!(!ts_exp.iter().any(|n| n.term == "session"), "boilerplate doc term >60% DF must be suppressed");
}

#[test]
fn sec5_pairwise_logistic_weight_fitter_converges_and_preserves_w0_on_empty() {
    let w_empty = fit_rerank_weights(&[], &STATIC_RERANK_W0, 0.1, 0.1, 200);
    assert_eq!(w_empty, STATIC_RERANK_W0);

    // Synthetic preference pairs where feature 0 (MaxSim) is higher for helpful.
    let diffs = vec![
        [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        [0.8, 0.1, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        [1.2, -0.1, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    ];
    let loss0 = pairwise_objective(&STATIC_RERANK_W0, &STATIC_RERANK_W0, &diffs, 0.05);
    let w_fit = fit_rerank_weights(&diffs, &STATIC_RERANK_W0, 0.05, 0.2, 50);
    let loss1 = pairwise_objective(&w_fit, &STATIC_RERANK_W0, &diffs, 0.05);
    let grad = adaptive::pairwise_gradient(&w_fit, &STATIC_RERANK_W0, &diffs, 0.05);
    let g_inf = grad.iter().map(|x| x.abs()).fold(0.0f64, f64::max);
    assert!(loss1 < loss0);
    assert!(g_inf < 1e-8, "Newton-Raphson should hit KKT optimum, got ||g||_inf={g_inf}");
    assert!(w_fit[0] > STATIC_RERANK_W0[0]);

    let (lam, _w_sel) = select_lambda(&diffs, &diffs, &STATIC_RERANK_W0, &[0.01, 0.1, 1.0], 0.2, 50);
    assert!(lam == 0.01 || lam == 0.1 || lam == 1.0);
}

#[test]
fn sec6_query_lora_identity_size_invalidation_and_learning() {
    let lora = QueryLoRA::init("potion-512d-i8-v1", 512, 16, 42);
    assert_eq!(lora.weight_bytes(), 65_536); // U (32,768) + V (32,768) = 65,536 bytes f32

    // Unit query vector -> identity at initialization (U = 0).
    let mut q = vec![0.0f32; 512];
    q[0] = 0.6;
    q[1] = 0.8;
    let q_init = lora.apply("potion-512d-i8-v1", &q);
    let diff: f32 = q.iter().zip(q_init.iter()).map(|(a, b)| (a - b).abs()).sum();
    assert!(diff < 1e-6);

    // Model-version mismatch falls back to q verbatim.
    assert_eq!(lora.apply("other-model-v2", &q), q);

    // Zero vector falls back cleanly.
    let zero = vec![0.0f32; 512];
    assert_eq!(lora.apply("potion-512d-i8-v1", &zero), zero);

    // Small deterministic training step changes output and improves margin.
    let mut small = QueryLoRA::init("m1", 8, 4, 7);
    let qs = vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
    let pos = vec![0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
    let neg = vec![0.0, -1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
    let m0: f32 = small.apply("m1", &qs).iter().zip(pos.iter().zip(neg.iter())).map(|(a, (p, n))| a * (p - n)).sum();
    small.train_pairs(&[(qs.clone(), pos.clone(), neg.clone())], 0.5, 0.01, 20);
    let m1: f32 = small.apply("m1", &qs).iter().zip(pos.iter().zip(neg.iter())).map(|(a, (p, n))| a * (p - n)).sum();
    assert!(m1 > m0, "expected margin to increase: {m0} -> {m1}");
}

#[test]
fn sec7_cross_project_transfer_defaults_isolated_and_requires_3_projects() {
    let conn = mem_db();
    assert_eq!(get_transfer_consent(&conn, 99).unwrap(), TransferConsent::default());
    set_transfer_consent(&conn, 1, TransferConsent { contribute: true, receive: true }, 10).unwrap();
    assert!(get_transfer_consent(&conn, 1).unwrap().contribute);

    let make_tbl = |pid: i64, w: f64| {
        let mut t = SparseAssocTable::empty(pid);
        t.neighbors.insert(
            "restart".into(),
            vec![adaptive::TermNeighbor { term: "duplicate".into(), weight: w, sessions: 4 }],
        );
        t
    };
    let allow: BTreeSet<(String, String)> = [("restart".into(), "duplicate".into())].into_iter().collect();
    let projects = vec![
        (1, TransferConsent { contribute: true, receive: true }, make_tbl(1, 0.5)),
        (2, TransferConsent { contribute: true, receive: false }, make_tbl(2, 0.6)),
        (3, TransferConsent { contribute: true, receive: false }, make_tbl(3, 0.7)),
        (4, TransferConsent { contribute: true, receive: false }, make_tbl(4, 0.8)),
    ];

    // Receiving project that did NOT opt in gets empty table.
    assert!(build_shared_transfer_table(1, TransferConsent::default(), &projects, &allow).is_empty());

    // Project 1 opted in -> own data excluded -> 3 other consenting projects support it.
    let shared = build_shared_transfer_table(1, TransferConsent { contribute: true, receive: true }, &projects, &allow);
    assert_eq!(shared.len(), 1);
    assert_eq!(shared[0].consenting_projects, TRANSFER_MIN_PROJECTS);
    assert!((shared[0].weight - 0.7).abs() < 1e-12); // mean of 0.6, 0.7, 0.8 (excludes 0.5)

    // Withdrawing one contributor drops below 3 -> empty.
    let mut withdrawn = projects.clone();
    withdrawn[3].1.contribute = false;
    assert!(build_shared_transfer_table(1, TransferConsent { contribute: true, receive: true }, &withdrawn, &allow).is_empty());
}
