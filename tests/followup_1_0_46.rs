use memorycastle::db;
use memorycastle::project::{self, Repo};
use memorycastle::store::{self, SaveOptions, SaveOutcome};
use memorycastle::validate;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static SEQ: AtomicUsize = AtomicUsize::new(0);

fn temp_repo(tag: &str) -> (rusqlite::Connection, project::Project, PathBuf) {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mc_1_0_47_{tag}_{}_{}", std::process::id(), n));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("memorycastle/journal")).unwrap();
    let conn = db::open_memory().unwrap();
    let repo = Repo { root: dir.clone(), main: dir.clone(), remote: None };
    let proj = project::ensure(&conn, &repo).unwrap();
    (conn, proj, dir)
}

#[test]
fn guides_with_date_header_are_exempt_from_mcj001_while_dated_notes_stay_strict() {
    let guide = "# How to manage the server\nAuthor: abhi+claude | Date: 2026-10-29\nFiles: `deploy.sh`\n\nA short, living guide for the owner.\n\n## The machine\nUbuntu 24.\n";
    assert!(validate::is_guide_note("memorycastle/journal/how-to-manage-the-server.md", guide));
    assert!(!validate::is_dated_note("memorycastle/journal/how-to-manage-the-server.md", guide));
    assert!(validate::validate_save(None, 1, "memorycastle/journal/how-to-manage-the-server.md", guide, false).is_empty());

    // Dated filename is always validated strictly, even if it contains "guide" text.
    let dated = "# How to manage something\nAuthor: abhi+claude | Date: 2026-10-29\n\nA living guide.\n";
    assert!(!validate::is_guide_note("memorycastle/journal/2026-10-29-guide.md", dated));
    assert!(validate::is_dated_note("memorycastle/journal/2026-10-29-guide.md", dated));
    assert!(validate::validate_save(None, 1, "memorycastle/journal/2026-10-29-guide.md", dated, false)
        .iter()
        .any(|i| i.rule == "MCJ001"));
}

#[test]
fn legacy_multi_decision_repair_preserves_fences_and_passes_two_imports() {
    let (mut conn, proj, dir) = temp_repo("repair_two_imports");
    let legacy = "# Business model\nDate: 2026-10-22\n\n## Decision\nStart free with optional pro tier.\n\n```md\n## Decision (example): leave fenced heading alone\n```\n\n## Decision (same day): purchases happen on the website\nKeep checkout on the web.\n\n## Decision (2026-10-23): invoice annually\nDiscount yearly plans.\n";
    assert!(validate::is_legacy_multi_decision(legacy));

    // Strict validation still rejects the unrepaired legacy note on fresh import.
    let rel = "memorycastle/journal/2026-10-22-business-model.md";
    let opts = SaveOptions { source: "user", force: false };
    assert!(store::save_note(&mut conn, &proj, rel, legacy, &opts).unwrap_err().to_string().contains("MCJ002"));

    // Reviewed repair converts ONLY secondary unfenced qualified headings.
    let repaired = validate::suggest_multi_decision_repair(legacy).expect("expected repair");
    assert!(repaired.contains("## Decision\nStart free"));
    assert!(repaired.contains("```md\n## Decision (example): leave fenced heading alone\n```"));
    assert!(repaired.contains("## Update (same day): purchases happen on the website"));
    assert!(repaired.contains("## Update (2026-10-23): invoice annually"));

    // Bare duplicate `## Decision` is NOT treated as legacy multi-decision.
    let bare_dup = "# Dup\nDate: 2026-12-21\n\n## Decision\nOne.\n\n## Decision\nTwo.\n";
    assert!(!validate::is_legacy_multi_decision(bare_dup));
    assert!(validate::suggest_multi_decision_repair(bare_dup).is_none());

    // First import adds; second repeat import reports Unchanged and preserves the exact note ID.
    assert_eq!(store::save_note(&mut conn, &proj, rel, &repaired, &opts).unwrap(), SaveOutcome::Added);
    let id1: i64 = conn.query_row("SELECT id FROM notes WHERE path = ?1", [rel], |r| r.get(0)).unwrap();
    assert_eq!(store::save_note(&mut conn, &proj, rel, &repaired, &opts).unwrap(), SaveOutcome::Unchanged);
    let id2: i64 = conn.query_row("SELECT id FROM notes WHERE path = ?1", [rel], |r| r.get(0)).unwrap();
    assert_eq!(id1, id2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn audit_journal_separates_file_and_diagnostic_counts_and_is_read_only() {
    let (mut conn, proj, dir) = temp_repo("audit_ro");
    let opts = SaveOptions { source: "user", force: false };

    // 1. Valid indexed note matching disk.
    let ok_rel = "memorycastle/journal/2026-12-20-ok.md";
    let ok_txt = "# Keep retries bounded\nDate: 2026-12-20\n\n## Decision\nBound retries at three.\n";
    std::fs::write(dir.join(ok_rel), ok_txt).unwrap();
    store::save_note(&mut conn, &proj, ok_rel, ok_txt, &opts).unwrap();

    // 2. Indexed note missing on disk (db_only).
    let ghost_rel = "memorycastle/journal/2026-12-19-ghost.md";
    store::save_note(&mut conn, &proj, ghost_rel, "# Ghost\nDate: 2026-12-19\n\n## Decision\nKept.\n", &opts).unwrap();

    // 3. Unfilled draft (2 diagnostics: MCJ004 + MCJ003 in 1 file).
    let draft_rel = "memorycastle/journal/2026-12-21-draft.md";
    let draft_txt = format!(
        "# {}\nDate: 2026-12-21\n\n## Decision\n<One sentence placeholder>\n",
        memorycastle::draft::PLACEHOLDER_TITLE
    );
    std::fs::write(dir.join(draft_rel), draft_txt).unwrap();

    // 4. Legacy multi-decision note (1 diagnostic: MCJ002 in 1 file).
    let legacy_rel = "memorycastle/journal/2026-10-22-legacy.md";
    std::fs::write(
        dir.join(legacy_rel),
        "# Legacy\nDate: 2026-10-22\n\n## Decision\nFirst.\n\n## Decision (same day): second\nSecond.\n",
    )
    .unwrap();

    // 5. Guide note (allowed, listed under guides).
    let guide_rel = "memorycastle/journal/how-to-ops.md";
    std::fs::write(dir.join(guide_rel), "# How to run ops\nDate: 2026-10-29\n\nLiving guide.\n").unwrap();

    let rep = validate::audit_journal(&conn, proj.id, &dir).unwrap();
    assert_eq!(rep.indexed_live, 2);
    assert_eq!(rep.on_disk, 4);
    assert_eq!(rep.unchanged, 1);
    assert_eq!(rep.would_add_ok, 1);
    assert_eq!(rep.would_add_blocked, 2);
    assert_eq!(rep.blocked_files, 2, "must count distinct blocked files");
    assert_eq!(rep.diagnostic_count, 3, "must count total diagnostics separately (2 draft + 1 legacy)");
    assert_eq!(rep.db_only, 1);
    assert_eq!(rep.guides, vec![guide_rel.to_string()]);

    let cats: Vec<(&str, &str)> = rep.omitted.iter().map(|e| (e.path.as_str(), e.category)).collect();
    assert!(cats.contains(&(draft_rel, "unfilled_draft")), "cats={cats:?}");
    assert!(cats.contains(&(legacy_rel, "legacy_multi_decision")), "cats={cats:?}");
    assert!(cats.contains(&(ghost_rel, "db_only")), "cats={cats:?}");

    // Read-only guarantee: DB still has exactly the 2 original notes.
    let count: i64 = conn.query_row("SELECT count(*) FROM notes", [], |r| r.get(0)).unwrap();
    assert_eq!(count, 2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn audit_rebuild_projection_matches_fresh_empty_store_import() {
    use sha2::{Digest, Sha256};
    let (mut conn, proj, dir) = temp_repo("rebuild_parity");
    let opts = SaveOptions { source: "user", force: false };

    // 1. Valid dated note already indexed and unchanged on disk.
    let ok_rel = "memorycastle/journal/2026-12-20-ok.md";
    let ok_txt = "# Keep retries bounded\nDate: 2026-12-20\n\n## Decision\nBound retries at three.\n";
    std::fs::write(dir.join(ok_rel), ok_txt).unwrap();
    store::save_note(&mut conn, &proj, ok_rel, ok_txt, &opts).unwrap();

    // 2. Legacy multi-decision note already indexed in the upgraded store (unchanged on disk).
    let legacy_rel = "memorycastle/journal/2026-10-22-business-model.md";
    let legacy_txt = "# Business model\nDate: 2026-10-22\n\n## Decision\nFirst choice.\n\n## Decision (same day): follow-up\nSecond choice.\n";
    std::fs::write(dir.join(legacy_rel), legacy_txt).unwrap();
    let legacy_hash = Sha256::digest(legacy_txt.as_bytes()).to_vec();
    conn.execute(
        "INSERT INTO notes(project_id, path, title, content, content_hash, source, saved_at, deleted_at, meta_json)
         VALUES (?1, ?2, 'Business model', ?3, ?4, 'user', 1, NULL, '{}')",
        rusqlite::params![proj.id, legacy_rel, legacy_txt, legacy_hash],
    )
    .unwrap();

    // 3. Guide note (allowed on both incremental and rebuild).
    let guide_rel = "memorycastle/journal/how-to-manage-the-server.md";
    let guide_txt = "# How to manage the server\nDate: 2026-10-29\n\nLiving guide.\n";
    std::fs::write(dir.join(guide_rel), guide_txt).unwrap();

    // 4. Unfilled draft skeleton (unindexed, 2 diagnostics: MCJ004 + MCJ003).
    let draft_rel = "memorycastle/journal/2026-12-21-draft.md";
    let draft_txt = format!(
        "# {}\nDate: 2026-12-21\n\n## Decision\n<placeholder>\n",
        memorycastle::draft::PLACEHOLDER_TITLE
    );
    std::fs::write(dir.join(draft_rel), draft_txt).unwrap();

    // Audit against the existing upgraded store.
    let rep = validate::audit_journal(&conn, proj.id, &dir).unwrap();
    // Incremental: 2 unchanged (ok + legacy), 1 would_add_ok (guide), 1 blocked file (draft, 2 diagnostics).
    assert_eq!(rep.unchanged, 2);
    assert_eq!(rep.would_add_ok, 1);
    assert_eq!(rep.blocked_files, 1);
    assert_eq!(rep.diagnostic_count, 2);
    // Clean rebuild: 2 accepted (ok + guide), 2 blocked files (legacy + draft, 3 diagnostics), 1 indexed at risk (legacy).
    assert_eq!(rep.rebuild_would_accept, 2);
    assert_eq!(rep.rebuild_blocked_files, 2);
    assert_eq!(rep.rebuild_diagnostic_count, 3);
    assert_eq!(rep.indexed_at_risk, 1);
    // Grouped buckets separate legacy multi-decision from unfilled drafts.
    assert_eq!(rep.legacy_multi_decision.len(), 1);
    assert_eq!(rep.legacy_multi_decision[0].path, legacy_rel);
    assert_eq!(rep.unfilled_drafts.len(), 1);
    assert_eq!(rep.unfilled_drafts[0].path, draft_rel);

    // Perform an actual fresh import into an empty DB and assert exact parity.
    let mut fresh_conn = db::open_memory().unwrap();
    let fresh_proj = project::ensure(&fresh_conn, &Repo { root: dir.clone(), main: dir.clone(), remote: None }).unwrap();
    let mut fresh_accepted = 0usize;
    let mut fresh_blocked_paths: Vec<String> = Vec::new();
    for rel in [legacy_rel, ok_rel, draft_rel, guide_rel] {
        let body = std::fs::read_to_string(dir.join(rel)).unwrap();
        match store::save_note(&mut fresh_conn, &fresh_proj, rel, &body, &opts) {
            Ok(_) => fresh_accepted += 1,
            Err(_) => fresh_blocked_paths.push(rel.to_string()),
        }
    }
    fresh_blocked_paths.sort();
    let mut projected = rep.rebuild_blocked_paths.clone();
    projected.sort();
    assert_eq!(fresh_accepted, rep.rebuild_would_accept);
    assert_eq!(fresh_blocked_paths, projected, "projected rebuild blocked paths must exactly match empty-store import");

    let _ = std::fs::remove_dir_all(&dir);
}
