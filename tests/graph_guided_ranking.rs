use memorycastle::db;
use memorycastle::evidence::{classify_value_request, verify_candidate, ValueKind, Verdict};
use memorycastle::journal_graph::{rerank_directed_refs, JournalGraph};
use memorycastle::search::{Hit, Trace};
use rusqlite::params;

fn make_hit(nid: i64, pid: i64, score: f32, ident: bool) -> Hit {
    Hit {
        chunk_id: nid,
        note_id: nid,
        project_id: pid,
        project: "p".into(),
        path: format!("memorycastle/journal/n{nid}.md"),
        heading: "Decision".into(),
        saved_at: 100,
        dated: None,
        source: "journal".into(),
        superseded_by: None,
        files: vec![],
        text: "text".into(),
        line: 1,
        end: 5,
        trace: Trace { score, confidence: 0.7, identifier: ident, ..Default::default() },
        code_changed: vec![],
        draft_modified: false,
        parts: vec![],
    }
}

#[test]
fn journal_graph_uses_superseded_by_and_pins_identifiers() {
    let conn = db::open_memory().unwrap();
    for pid in [1i64, 2i64] {
        conn.execute("INSERT INTO projects(id, name, paths, added_at) VALUES (?1, ?2, '[]', 1)", params![pid, format!("proj{pid}")]).unwrap();
    }
    conn.execute("INSERT INTO notes(id, project_id, path, title, content, content_hash, source, saved_at) VALUES (1, 1, 'a.md', 'A', 'c', zeroblob(32), 'journal', 1)", []).unwrap();
    conn.execute("INSERT INTO notes(id, project_id, path, title, content, content_hash, source, saved_at) VALUES (2, 1, 'b.md', 'B', 'c', zeroblob(32), 'journal', 2)", []).unwrap();
    conn.execute("INSERT INTO notes(id, project_id, path, title, content, content_hash, source, saved_at) VALUES (3, 2, 'c.md', 'C', 'c', zeroblob(32), 'journal', 3)", []).unwrap();
    conn.execute("INSERT INTO notes(id, project_id, path, title, content, content_hash, source, saved_at) VALUES (4, 1, 'd.md', 'D', 'c', zeroblob(32), 'journal', 4)", []).unwrap();

    // Real link kinds only: 0 = File, 1 = Note, 2 = Symbol.
    conn.execute("INSERT INTO links(note_id, project_id, kind, target) VALUES (1, 1, 2, 'process')", []).unwrap();
    conn.execute("INSERT INTO links(note_id, project_id, kind, target) VALUES (2, 1, 2, 'process')", []).unwrap();
    conn.execute("INSERT INTO links(note_id, project_id, kind, target) VALUES (3, 2, 2, 'process')", []).unwrap();
    conn.execute("INSERT INTO links(note_id, project_id, kind, target) VALUES (1, 1, 1, 'b.md')", []).unwrap();

    let g = JournalGraph::build(&conn, &[1, 2]).unwrap();
    assert_eq!(g.pair_support(1, 3, true), 0.0, "cross-project must be 0.0");
    assert!(g.pair_support(2, 1, false) >= 1.0, "directed ref 1 -> 2 must support 2");
    assert_eq!(g.pair_support(1, 2, false), 0.0, "reverse without ref must be 0.0");
    assert_eq!(g.pair_support(1, 1, true), 0.0, "self-support must be 0.0");

    // Fast SQL path in SHADOW mode: computes diff without mutating `hits`.
    let mut hits = vec![make_hit(1, 1, 2.0, false), make_hit(4, 1, 1.02, false), make_hit(2, 1, 1.00, false)];
    let diff = rerank_directed_refs(&conn, &mut hits, 0.20, false).unwrap();
    assert!(diff.moved_count >= 1);
    assert_eq!(hits[1].note_id, 4, "shadow mode must NOT mutate hit order");

    // Fast SQL path in APPLY mode: promotes referenced note 2 above unlinked note 4.
    let diff_apply = rerank_directed_refs(&conn, &mut hits, 0.20, true).unwrap();
    assert!(diff_apply.moved_count >= 1);
    assert_eq!(hits[1].note_id, 2, "apply mode should promote referenced note 2 above 4");

    // Identifier protection: boosted note 2 must NEVER overtake pinned identifier note 4.
    let mut pinned = vec![make_hit(1, 1, 2.0, false), make_hit(4, 1, 1.02, true), make_hit(2, 1, 1.00, false)];
    let _ = rerank_directed_refs(&conn, &mut pinned, 0.50, true).unwrap();
    assert_eq!(pinned[1].note_id, 4, "exact identifier winner must stay pinned in slot 1");

    // Real supersession via `notes.superseded_by` (NOT nonexistent link kind 3!).
    conn.execute("UPDATE notes SET superseded_by = 'b.md' WHERE id = 1", []).unwrap();
    let g2 = JournalGraph::build(&conn, &[1]).unwrap();
    assert!(g2.superseded.contains(&1));
    assert_eq!(g2.pair_support(2, 1, true), 0.0, "superseded note must never endorse");
    let mut sup_hits = vec![make_hit(1, 1, 2.0, false), make_hit(4, 1, 1.02, false), make_hit(2, 1, 1.00, false)];
    let sup_diff = rerank_directed_refs(&conn, &mut sup_hits, 0.20, true).unwrap();
    assert_eq!(sup_diff.boosted_count, 0, "superseded seed must not propagate in fast SQL path");
}

#[test]
fn evidence_verifier_passes_all_review_probes() {
    // Review Probe 1: version string must NOT satisfy timeout request.
    assert_eq!(classify_value_request("What timeout did we choose?"), Some(ValueKind::Duration));
    assert_eq!(verify_candidate("What timeout did we choose?", "Decision", "Version 1.0.48"), Verdict::Unresolved);
    assert_eq!(verify_candidate("What timeout did we choose?", "Decision", "Timeout is 500 ms."), Verdict::Supported);

    // Review Probe 2: unrelated count ("12 retries") must NOT satisfy transition ("80 ms to 240 ms").
    assert_eq!(classify_value_request("Why change from 80 ms to 240 ms?"), Some(ValueKind::Transition));
    assert_eq!(verify_candidate("Why change from 80 ms to 240 ms?", "Decision", "We tried 12 retries"), Verdict::Unresolved);
    assert_eq!(verify_candidate("Why change from 80 ms to 240 ms?", "Decision", "Raised ceiling from 80 ms to 240 ms."), Verdict::Supported);

    // Review Probe 3: symptom-only jitter question must NOT be classified as Duration.
    assert_eq!(classify_value_request("Why does jitter cause dropped audio?"), None);
    assert_eq!(verify_candidate("Why does jitter cause dropped audio?", "Decision", "Packets arrive late"), Verdict::Unclassified);

    // Existing core checks:
    assert_eq!(verify_candidate("what exact backoff multiplier did we pick", "Decision", "Retry up to five attempts before failing."), Verdict::Unresolved);
    assert_eq!(verify_candidate("what exact backoff multiplier did we pick", "Decision", "The retry delay doubles after each failed attempt."), Verdict::Supported);
    assert_eq!(verify_candidate("what timeout cancels a hung compile", "Rejected", "Tried a 5000 ms timeout and dropped it."), Verdict::Unresolved);
    assert_eq!(verify_candidate("what max size limit did we pick", "Decision", "There is no fixed limit on note length."), Verdict::Supported);

    // Round-2 review probes (local property binding, wrong unit, reversed transition direction):
    assert_eq!(verify_candidate("What upload timeout did we choose?", "Decision", "UI animation lasts 50 ms."), Verdict::Unresolved);
    assert_eq!(verify_candidate("What upload timeout did we choose?", "Decision", "Upload timeout is 500 ms."), Verdict::Supported);
    assert_eq!(verify_candidate("How many retries did we set?", "Decision", "File is 32 MB."), Verdict::Unresolved);
    assert_eq!(verify_candidate("How many retries did we set?", "Decision", "Configured 5 retries before aborting."), Verdict::Supported);
    assert_eq!(verify_candidate("Why change from 80 ms to 240 ms?", "Decision", "Changed from 240 ms to 80 ms."), Verdict::Contradicted);

    // October regression fixes (plural units, conceptual ceiling, 38x multiplier, rounded %):
    assert_eq!(verify_candidate("how long does the server keep an undelivered message", "Decision", "Server retains undelivered messages for 30 days."), Verdict::Supported);
    assert_eq!(classify_value_request("why estimated savings is called ceiling"), None);
    assert_eq!(classify_value_request("confidence cosine floor and ceiling"), None);
    assert_eq!(verify_candidate("serial compilation speed versus pdfLaTeX", "Measured", "Native engine runs 38x faster than pdfLaTeX."), Verdict::Supported);
    assert_eq!(verify_candidate("LPPL improvement from 61% to 100%", "Measured", "LPPL parity improved 61.5% → 100.0%."), Verdict::Supported);
}
