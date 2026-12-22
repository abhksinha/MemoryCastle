use memorycastle::db;
use memorycastle::typed_relations::{build_for_project, extract_note_relations, summarize, RelationKind};

#[test]
fn extracts_fixes_rejects_and_configures_without_leaking_rejected_configs() {
    let md = r#"# Use bounded soft penalty
## Decision
Keep `MEMORYCASTLE_EVIDENCE=soft` because it fixes the October regressions without losing absent accuracy.
Set `DEFAULT_BETA = 0.10` for directed references.

## Rejected
- `MAXSIM_HINGE = 0.25` caused regressions.
- Hard suppression via `Unresolved` drop lowered October MRR.
"#;
    let edges = extract_note_relations(1, 42, md);
    assert!(edges.iter().any(|e| e.kind == RelationKind::Fixes), "edges={edges:?}");
    assert!(edges.iter().any(|e| e.kind == RelationKind::Rejects && e.target == "Unresolved"), "edges={edges:?}");
    assert!(edges.iter().any(|e| e.kind == RelationKind::Rejects && e.target == "MAXSIM_HINGE = 0.25"), "edges={edges:?}");
    assert!(edges.iter().any(|e| e.kind == RelationKind::Configures && e.target == "DEFAULT_BETA=0.10"), "edges={edges:?}");
    assert!(
        !edges.iter().any(|e| e.kind == RelationKind::Configures && e.target.contains("MAXSIM_HINGE")),
        "rejected config must NEVER be emitted as active configures fact: {edges:?}"
    );
}

#[test]
fn build_for_project_verifies_supersedes_direction_and_code_existence() {
    let conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(id, name, paths, added_at) VALUES (1, 'p1', '[]', 1)", []).unwrap();
    conn.execute(
        "INSERT INTO notes(id, project_id, path, title, content, content_hash, source, saved_at, superseded_by)
         VALUES (10, 1, 'j/old.md', 'old', '## Decision\nSet `OLD_PARAM = 1`.', X'01', 't', 1, 'j/new.md')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO notes(id, project_id, path, title, content, content_hash, source, saved_at)
         VALUES (11, 1, 'j/new.md', 'new', '## Decision\nFixes `jitter` timeout.\n## Rejected\n- `retry_loop` caused spikes.', X'02', 't', 2)",
        [],
    )
    .unwrap();
    // Real code index entries for verification.
    conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (1, 'src/journal_graph.rs', X'01', 'rs', 1)", []).unwrap();
    conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (1, 'tests/graph.rs', X'01', 'rs', 1)", []).unwrap();
    conn.execute("INSERT INTO code_defs(project_id, path, name, kind, line, end_line, owner) VALUES (1, 'src/journal_graph.rs', 'rerank_directed_refs', 'fn', 1, 50, '')", []).unwrap();

    // Link from superseded note must be ignored.
    conn.execute("INSERT INTO links(project_id, note_id, kind, target) VALUES (1, 10, 0, 'src/journal_graph.rs')", []).unwrap();
    // Active links: verified symbol, verified file, verified test file, unverified missing symbol.
    conn.execute("INSERT INTO links(project_id, note_id, kind, target) VALUES (1, 11, 2, 'rerank_directed_refs')", []).unwrap();
    conn.execute("INSERT INTO links(project_id, note_id, kind, target) VALUES (1, 11, 0, 'src/journal_graph.rs')", []).unwrap();
    conn.execute("INSERT INTO links(project_id, note_id, kind, target) VALUES (1, 11, 0, 'tests/graph.rs')", []).unwrap();
    conn.execute("INSERT INTO links(project_id, note_id, kind, target) VALUES (1, 11, 2, 'nonexistent_sym')", []).unwrap();

    let edges = build_for_project(&conn, Some(1)).unwrap();
    let counts = summarize(&edges);

    // Direction check: NEW (11) --supersedes--> OLD ('j/old.md').
    let sup = edges.iter().find(|e| e.kind == RelationKind::Supersedes).expect("missing supersedes edge");
    assert_eq!(sup.src_note_id, 11, "supersedes src must be NEW note");
    assert_eq!(sup.target, "j/old.md", "supersedes target must be OLD note path");

    // Superseded note's OLD_PARAM and links must be excluded.
    assert!(!edges.iter().any(|e| e.src_note_id == 10), "superseded note must not emit active edges: {edges:?}");
    assert_eq!(counts.get(&RelationKind::ImplementedBy).copied().unwrap_or(0), 2);
    assert_eq!(counts.get(&RelationKind::TestedBy).copied().unwrap_or(0), 1);
    assert_eq!(counts.get(&RelationKind::References).copied().unwrap_or(0), 1);
    assert_eq!(counts.get(&RelationKind::Fixes).copied().unwrap_or(0), 1);
    assert_eq!(counts.get(&RelationKind::Rejects).copied().unwrap_or(0), 1);
}
