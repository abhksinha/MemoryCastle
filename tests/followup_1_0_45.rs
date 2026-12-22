use memorycastle::db;
use memorycastle::draft;
use memorycastle::project::{self, Repo, Scope};
use memorycastle::render;
use memorycastle::search::{self, Mode, ModelSource, SearchOptions};
use memorycastle::store::{self, SaveOptions};
use memorycastle::validate;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static SEQ: AtomicUsize = AtomicUsize::new(0);

fn temp_repo(tag: &str) -> (rusqlite::Connection, project::Project, PathBuf) {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mc_1_0_45_{tag}_{}_{}", std::process::id(), n));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("memorycastle/journal")).unwrap();
    let conn = db::open_memory().unwrap();
    let repo = Repo { root: dir.clone(), main: dir.clone(), remote: None };
    let proj = project::ensure(&conn, &repo).unwrap();
    (conn, proj, dir)
}

#[test]
fn draft_provenance_enforces_mcj006_and_clears_on_valid_save() {
    let (mut conn, proj, dir) = temp_repo("mcj006_prov");
    let opts = SaveOptions { source: "user", force: false };

    // A standalone non-code note without Files: is accepted cleanly.
    let pref = "memorycastle/journal/2026-12-21-style-pref.md";
    store::save_note(
        &mut conn,
        &proj,
        pref,
        "# Prefer concise CLI summaries\nDate: 2026-12-21\n\n## Decision\nKeep CLI summaries concise because long tables hide key decisions.\n",
        &opts,
    )
    .unwrap();

    // A source-scoped draft (recorded by `draft::write`) MUST include Files:.
    let rel = "memorycastle/journal/2026-12-21-feature.md";
    draft::mark_source_scoped(&conn, proj.id, rel).unwrap();
    assert!(draft::is_source_scoped(&conn, proj.id, rel));

    let err = store::save_note(
        &mut conn,
        &proj,
        rel,
        "# Keep retry cap per request\nDate: 2026-12-21\n\n## Decision\nLimit retries per request so one failing call cannot starve unrelated requests.\n",
        &opts,
    )
    .unwrap_err();
    assert!(err.to_string().contains("MCJ006"), "expected MCJ006, got: {err}");
    // Still marked source-scoped after a blocked save.
    assert!(draft::is_source_scoped(&conn, proj.id, rel));

    // Adding Files: lets the save succeed and clears the provenance marker.
    store::save_note(
        &mut conn,
        &proj,
        rel,
        "# Keep retry cap per request\nDate: 2026-12-21\nFiles: `src/client.rs`\n\n## Decision\nLimit retries per request so one failing call cannot starve unrelated requests.\n",
        &opts,
    )
    .unwrap();
    assert!(!draft::is_source_scoped(&conn, proj.id, rel));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn draft_write_emits_minimal_template_and_marks_source_scoped() {
    let (conn, proj, dir) = temp_repo("draft_min");
    store::set_session(&conn, proj.id, "s1", Some("agent")).unwrap();
    conn.execute(
        "INSERT INTO edits(at, project_id, path, whole, range_bytes, session) VALUES (?1, ?2, 'src/client.rs', 1, 100, 's1')",
        rusqlite::params![memorycastle::sys::now(), proj.id],
    )
    .unwrap();

    let path = draft::write(&conn, proj.id, &dir).unwrap().expect("expected draft");
    let text = std::fs::read_to_string(&path).unwrap();
    let rel = path.strip_prefix(&dir).unwrap().to_string_lossy().replace('\\', "/");
    assert!(text.contains("## Decision"));
    assert!(!text.contains("## Rejected"), "minimal draft should omit empty Rejected");
    assert!(!text.contains("## Measured"), "minimal draft should omit empty Measured");
    assert!(!text.contains("## Open"), "minimal draft should omit empty Open");
    assert!(draft::is_source_scoped(&conn, proj.id, &rel));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mark_code_changed_flags_draft_modified_and_renders_notice() {
    let (mut conn, proj, dir) = temp_repo("stale_draft");
    let rel = "memorycastle/journal/2026-12-21-atomic.md";
    let valid = "# Use atomic rename for config writes\nDate: 2026-12-21\nFiles: `src/config.rs`\n\n## Decision\nUse atomic rename when updating config because partial writes corrupt startup.\n";
    std::fs::write(dir.join(rel), valid).unwrap();
    store::save_note(&mut conn, &proj, rel, valid, &SaveOptions { source: "user", force: false }).unwrap();

    let scope = Scope::single(proj.id);
    let sopts = SearchOptions { k: 5, mode: Mode::Keyword, working: Vec::new() };
    let (mut hits, _) = search::search(&conn, &scope, "atomic rename config", &sopts, ModelSource::None).unwrap();
    search::mark_code_changed(&conn, &dir, &mut hits).unwrap();
    assert!(!hits[0].draft_modified, "unmodified note must not be flagged");

    // Replace file on disk with an invalid Context-only draft (blocked on save).
    let broken = "# Use atomic rename for config writes\nDate: 2026-12-21\n\n## Context\nOnly context.\n";
    std::fs::write(dir.join(rel), broken).unwrap();
    assert!(store::save_note(&mut conn, &proj, rel, broken, &SaveOptions { source: "user", force: false }).is_err());

    let (mut hits2, _) = search::search(&conn, &scope, "atomic rename config", &sopts, ModelSource::None).unwrap();
    search::mark_code_changed(&conn, &dir, &mut hits2).unwrap();
    assert!(hits2[0].draft_modified, "modified draft on disk must be flagged on recall");

    let rendered_brief = render::search(
        &conn,
        &hits2,
        &[],
        &render::Options {
            query: "atomic rename config",
            sections: false,
            whole: false,
            brief: true,
            explain: false,
            abs: false,
            repo_root: Some(&dir),
            project_id: Some(proj.id),
        },
    )
    .unwrap();
    assert!(rendered_brief.text.contains("older indexed version"), "got: {}", rendered_brief.text);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dedupe_files_header_and_measured_units_warning() {
    let input = "# Title\nFiles: `src/a.rs`, src/b.rs, `src/a.rs`, `src/b.rs`\n\n## Decision\nKeep `src/a.rs` and `src/a.rs` unchanged in prose.\n";
    let deduped = validate::dedupe_files_header(input).expect("expected dedupe");
    assert!(deduped.contains("Files: `src/a.rs`, src/b.rs\n"));
    assert!(deduped.contains("Keep `src/a.rs` and `src/a.rs` unchanged in prose."));
    assert!(validate::dedupe_files_header(&deduped).is_none());

    assert!(validate::measured_missing_units("- Latency went from 12 to 8\n"));
    assert!(!validate::measured_missing_units("- Latency went from 12 ms to 8 ms on 4 gold sets\n"));
    assert!(!validate::measured_missing_units("- Recall rose from 70% to 85% (17/20)\n"));
    assert!(!validate::measured_missing_units("- MRR 0.728 across 44 absent checks\n"));
    assert!(!validate::measured_missing_units("- Speedup 3.2x (12ms -> 3.8ms)\n"));

    let bare_note = "# Test\nDate: 2026-12-21\nFiles: `src/a.rs`\n\n## Decision\nKeep baseline because variance exceeded signal.\n\n## Measured\n- Dropped from 42 to 19\n";
    assert!(store::lint(bare_note).iter().any(|w| w.contains("without units")));
}

#[test]
fn merge_queries_downgrades_weak_secondary_identifier_instead_of_dropping() {
    let (mut conn, proj, dir) = temp_repo("downgrade_id");
    let opts = SaveOptions { source: "user", force: false };
    let rel = "memorycastle/journal/2026-12-21-foo.md";
    store::save_note(
        &mut conn,
        &proj,
        rel,
        "# Handle RARE_TOKEN cleanly\nDate: 2026-12-21\nFiles: `src/a.rs`\n\n## Decision\nLog RARE_TOKEN once because repeated warnings flood stderr.\n",
        &opts,
    )
    .unwrap();
    let scope = Scope::single(proj.id);
    let sopts = SearchOptions { k: 5, mode: Mode::Keyword, working: Vec::new() };
    let mut hits = search::search(&conn, &scope, "RARE_TOKEN", &sopts, ModelSource::None).unwrap().0;
    assert_eq!(hits.len(), 1);
    hits[0].trace.cosine = Some(0.2);
    hits[0].trace.identifier = true;
    hits[0].trace.judged = 0.1; // below MIN_CONFIDENCE_MODEL

    let merged = search::merge_queries_with(vec![Vec::new(), hits], 5, true);
    assert_eq!(merged.len(), 1, "weak secondary identifier should be downgraded, not dropped");
    assert!(!merged[0].trace.identifier, "identifier flag must be cleared when below floor");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn untouched_historical_multi_decision_note_returns_unchanged() {
    use sha2::{Digest, Sha256};
    let (mut conn, proj, dir) = temp_repo("hist_unchanged");
    let rel = "memorycastle/journal/2026-10-27-legacy.md";
    let legacy = "# Legacy multi-decision\nDate: 2026-10-27\n\n## Decision\nFirst choice.\n\n## Decision\nSecond choice.\n";
    let hash = Sha256::digest(legacy.as_bytes()).to_vec();
    conn.execute(
        "INSERT INTO notes(project_id, path, title, content, content_hash, source, saved_at, deleted_at, meta_json)
         VALUES (?1, ?2, 'Legacy', ?3, ?4, 'user', 1, NULL, '{}')",
        rusqlite::params![proj.id, rel, legacy, hash],
    )
    .unwrap();

    // Unchanged historical note returns Unchanged without blocking.
    let out = store::save_note(&mut conn, &proj, rel, legacy, &SaveOptions { source: "sync", force: false }).unwrap();
    assert_eq!(out, store::SaveOutcome::Unchanged);

    // Modifying it still validates and blocks duplicate Decision (MCJ002).
    let edited = format!("{legacy}\nExtra note.\n");
    let err = store::save_note(&mut conn, &proj, rel, &edited, &SaveOptions { source: "user", force: false }).unwrap_err();
    assert!(err.to_string().contains("MCJ002"), "got: {err}");

    let _ = std::fs::remove_dir_all(&dir);
}
