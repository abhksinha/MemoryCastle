use memorycastle::chunk;
use memorycastle::db;
use memorycastle::gate;
use memorycastle::graph;
use memorycastle::project::Project;
use memorycastle::store::{self, SaveOptions};

fn test_project(conn: &rusqlite::Connection) -> Project {
    conn.execute(
        "INSERT INTO projects(name, paths, added_at) VALUES ('testproj', '[]', 1)",
        [],
    )
    .unwrap();
    let id = conn.last_insert_rowid();
    Project { id, name: "testproj".into(), paths: vec![".".into()], group: None }
}

#[test]
fn frontmatter_parses_and_preserves_chunk_line_numbers() {
    let note = "\
---
id: early-delivery-acks
updated_at: 2026-12-18T11:55:00+05:30
status: verified
scope: messaging.delivery
symbols: [MsgLedger::ensure_registered, run_post_commit_fanout_worker]
invariant: Preserve authenticated delivery state through commit.
tests: [durable_fanout_preserves_early_bound_ack]
evidence: [bench/scale/2026-12-18-dcp-fix.md]
---
# Early delivery ACKs

## Decision
Reuse the existing delivery record after commit.
";
    let fm = chunk::frontmatter(note);
    assert_eq!(fm.id.as_deref(), Some("early-delivery-acks"));
    assert_eq!(fm.status.as_deref(), Some("verified"));
    assert_eq!(fm.scope.as_deref(), Some("messaging.delivery"));
    assert_eq!(fm.symbols, vec!["MsgLedger::ensure_registered", "run_post_commit_fanout_worker"]);
    assert_eq!(fm.invariant.as_deref(), Some("Preserve authenticated delivery state through commit."));
    assert_eq!(fm.tests, vec!["durable_fanout_preserves_early_bound_ack"]);
    assert_eq!(fm.evidence, vec!["bench/scale/2026-12-18-dcp-fix.md"]);
    assert!(chunk::dated(note).is_some());

    let chunks = chunk::split(note);
    let decision = chunks.iter().find(|c| c.heading_path.ends_with("Decision")).unwrap();
    // Frontmatter is 10 lines, `# Early delivery ACKs` line 11, blank 12,
    // `## Decision` line 13, body starts on line 14.
    assert_eq!(decision.line, 14, "chunks={chunks:?}");
}

#[test]
fn lifecycle_status_orders_verified_before_proposed_and_rejected() {
    let mut conn = db::open_memory().unwrap();
    let proj = test_project(&conn);
    let opts = SaveOptions { source: "test", force: true };

    let proposed = "\
---
id: prop-1
status: proposed
scope: messaging.delivery
---
# Proposed change
Files: `src/ledger.rs`

## Decision
Consider batching `ensure_registered` calls.
";
    let rejected = "\
---
id: rej-1
status: rejected
scope: messaging.delivery
---
# Rejected approach
Files: `src/ledger.rs`

## Decision
Do not drop `ensure_registered` records on commit.
";
    let verified = "\
---
id: ver-1
status: verified
scope: messaging.delivery
invariant: Reuse the existing delivery record after commit.
tests: [durable_fanout_preserves_early_bound_ack]
---
# Verified invariant
Files: `src/ledger.rs`

## Decision
Reuse the existing delivery record inside `ensure_registered`.
";

    store::save_note(&mut conn, &proj, "memorycastle/journal/a-verified.md", verified, &opts).unwrap();
    store::save_note(&mut conn, &proj, "memorycastle/journal/b-proposed.md", proposed, &opts).unwrap();
    store::save_note(&mut conn, &proj, "memorycastle/journal/c-rejected.md", rejected, &opts).unwrap();

    let notes = graph::notes_for(&conn, proj.id, graph::Kind::File, "src/ledger.rs").unwrap();
    let ids: Vec<&str> = notes.iter().map(|n| n.path.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "memorycastle/journal/a-verified.md",
            "memorycastle/journal/b-proposed.md",
            "memorycastle/journal/c-rejected.md",
        ]
    );
    assert_eq!(notes[0].status, "verified");
    assert_eq!(notes[1].status, "proposed");
    assert_eq!(notes[2].status, "rejected");
}

#[test]
fn fingerprint_dedup_suppresses_unchanged_and_reissues_changed() {
    let conn = db::open_memory().unwrap();
    let sid = "sess-fp-1";

    // Mark note 10 with fp "aaa111".
    gate::mark_notes_shown_fp(&conn, sid, [(10, "aaa111".to_string())].into_iter()).unwrap();
    let shown = gate::notes_shown_fingerprints(&conn, sid).unwrap();
    assert_eq!(shown.get(&10).map(String::as_str), Some("aaa111"));

    // Simulate note 10 changing to "bbb222".
    assert_ne!(shown.get(&10).map(String::as_str), Some("bbb222"));
    gate::mark_notes_shown_fp(&conn, sid, [(10, "bbb222".to_string())].into_iter()).unwrap();
    let shown2 = gate::notes_shown_fingerprints(&conn, sid).unwrap();
    assert_eq!(shown2.get(&10).map(String::as_str), Some("bbb222"));

    // Legacy id-only entry stays readable.
    db::meta_set(&conn, &format!("gatenotes:{sid}"), "1,2:deadbeef").unwrap();
    let legacy = gate::notes_shown_fingerprints(&conn, sid).unwrap();
    assert_eq!(legacy.get(&1).map(String::as_str), Some(""));
    assert_eq!(legacy.get(&2).map(String::as_str), Some("deadbeef"));
}

#[test]
fn find_note_by_source_resolves_slug_stem_and_path() {
    let mut conn = db::open_memory().unwrap();
    let proj = test_project(&conn);
    let opts = SaveOptions { source: "test", force: true };

    let content = "\
---
id: early-delivery-acks
status: verified
tests: [durable_fanout_preserves_early_bound_ack]
---
# Early delivery ACKs

## Decision
Reuse existing record.
";
    store::save_note(&mut conn, &proj, "memorycastle/journal/2026-12-18-early-delivery-acks.md", content, &opts).unwrap();

    let by_slug = store::find_note_by_source(&conn, proj.id, "early-delivery-acks").unwrap().unwrap();
    let by_stem = store::find_note_by_source(&conn, proj.id, "2026-12-18-early-delivery-acks").unwrap().unwrap();
    let by_path = store::find_note_by_source(&conn, proj.id, "memorycastle/journal/2026-12-18-early-delivery-acks.md").unwrap().unwrap();
    assert_eq!(by_slug.0, by_stem.0);
    assert_eq!(by_slug.0, by_path.0);

    let meta = store::note_meta(&conn, by_slug.0).unwrap();
    assert_eq!(meta.slug, "early-delivery-acks");
    assert_eq!(meta.status, "verified");
    assert_eq!(meta.tests, vec!["durable_fanout_preserves_early_bound_ack"]);
    assert_eq!(meta.fingerprint.len(), 12);
}
