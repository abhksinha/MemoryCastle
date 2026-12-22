use memorycastle::project::{Repo, Scope};
use memorycastle::search::{self, Mode, ModelSource, SearchOptions};
use memorycastle::store::{self, SaveOptions, SaveOutcome};
use memorycastle::validate::{self, Severity};
use memorycastle::{db, project};

fn setup(tag: &str) -> (rusqlite::Connection, memorycastle::project::Project, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("mc_1043_fu_{}_{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let conn = db::open_memory().unwrap();
    let repo = Repo { root: dir.clone(), main: dir.clone(), remote: None };
    let proj = project::ensure(&conn, &repo).unwrap();
    (conn, proj, dir)
}

#[test]
fn blocks_all_five_invalid_dated_decision_forms_and_never_indexes_them() {
    let (mut conn, proj, dir) = setup("five_invalid");
    let opts = SaveOptions { source: "user", force: true }; // --force must NOT bypass validation!
    let cases = [
        ("memorycastle/journal/2026-12-21-missing.md", "# Title\nAuthor: a+b | Date: 2026-12-21\n\n## Context\nOnly context.\n", "MCJ001"),
        ("memorycastle/journal/2026-12-21-empty.md", "# Title\nAuthor: a+b | Date: 2026-12-21\n\n## Decision\n   \n", "MCJ001"),
        ("memorycastle/journal/2026-12-21-dup.md", "# Title\nAuthor: a+b | Date: 2026-12-21\n\n## Decision\nFirst choice.\n\n## Decision\nSecond choice.\n", "MCJ002"),
        ("memorycastle/journal/2026-12-21-fenced.md", "# Title\nAuthor: a+b | Date: 2026-12-21\n\n## Decision\n```md\nReal-looking prose inside a fence only.\n```\n", "MCJ001"),
        ("memorycastle/journal/2026-12-21-placeholder.md", "# Title\nAuthor: a+b | Date: 2026-12-21\n\n## Decision\n<One sentence under 200 characters: what was chosen, and why.>\n", "MCJ003"),
        ("memorycastle/journal/2026-12-21-tilde.md", "# Title\nAuthor: a+b | Date: 2026-12-21\n\n~~~md\n## Decision\nHidden in tilde fence.\n~~~\n", "MCJ001"),
    ];
    for (rel, body, expected_rule) in cases {
        let err = store::save_note(&mut conn, &proj, rel, body, &opts).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains(expected_rule), "expected {expected_rule} for {rel}, got: {msg}");
    }
    let count: i64 = conn.query_row("SELECT count(*) FROM notes", [], |r| r.get(0)).unwrap();
    assert_eq!(count, 0, "no invalid dated decision may enter the store");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn invalid_update_preserves_previously_valid_decision_until_fixed() {
    let (mut conn, proj, dir) = setup("preserve_valid");
    let rel = "memorycastle/journal/2026-12-21-keep-retry.md";
    let valid = "# Keep retry limits per request\nAuthor: a+b | Date: 2026-12-21\nFiles: `src/client.rs`\n\n## Decision\nLimit retries per request so one failing call cannot exhaust unrelated budgets.\n";
    let opts = SaveOptions { source: "user", force: false };
    assert_eq!(store::save_note(&mut conn, &proj, rel, valid, &opts).unwrap(), SaveOutcome::Added);

    // Replace Decision with Context only -> must FAIL and preserve original Decision!
    let broken = "# Keep retry limits per request\nAuthor: a+b | Date: 2026-12-21\nFiles: `src/client.rs`\n\n## Context\nDropped the decision by mistake.\n";
    let err = store::save_note(&mut conn, &proj, rel, broken, &opts).unwrap_err();
    assert!(err.to_string().contains("MCJ001"));

    let stored: String = conn.query_row("SELECT content FROM notes WHERE path = ?1", [rel], |r| r.get(0)).unwrap();
    assert!(stored.contains("Limit retries per request"), "prior valid decision must survive failed update");

    // Corrected save succeeds and updates once.
    let fixed = "# Keep retry limits per request\nAuthor: a+b | Date: 2026-12-21\nFiles: `src/client.rs`\n\n## Decision\nLimit retries to three per request so one caller cannot starve peers.\n";
    assert_eq!(store::save_note(&mut conn, &proj, rel, fixed, &opts).unwrap(), SaveOutcome::Updated);
    let stored2: String = conn.query_row("SELECT content FROM notes WHERE path = ?1", [rel], |r| r.get(0)).unwrap();
    assert!(stored2.contains("three per request"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn self_contained_decision_without_context_passes_silently_and_accepts_non_english() {
    let minimal = "# Keep retry limits per request\nAuthor: a+b | Date: 2026-12-21\nFiles: `src/client.rs`\n\n## Decision\nLimit retries per request because a shared counter lets one failing request exhaust the budget.\n";
    let warnings = store::lint(minimal);
    assert!(
        !warnings.iter().any(|w| w.contains("## Context")),
        "self-contained Decision must not warn about missing Context: {warnings:?}"
    );
    let issues = validate::validate_save(None, 1, "memorycastle/journal/2026-12-21-retry.md", minimal, true);
    assert!(issues.is_empty(), "minimal valid note must pass validation: {issues:?}");

    // Short / non-English rationale without "because" passes.
    let non_en = "# Retries par requête\nDate: 2026-12-21\n\n## Decision\nUn compteur partagé épuise le budget.\n";
    assert!(validate::validate_save(None, 1, "memorycastle/journal/2026-12-21-fr.md", non_en, false).is_empty());

    // Source-associated decision without Files blocks with MCJ006.
    let missing_files = validate::validate_save(None, 1, "memorycastle/journal/2026-12-21-src.md", non_en, true);
    assert!(missing_files.iter().any(|i| i.rule == "MCJ006" && i.severity == Severity::Error));

    // Living tracker without date is never blocked.
    let tracker = "# App bugs\n\n- [ ] something open\n";
    assert!(validate::validate_save(None, 1, "memorycastle/journal/app-bugs.md", tracker, false).is_empty());
}

#[test]
fn rejects_self_supersession_and_supersession_cycles() {
    let (mut conn, proj, dir) = setup("cycles");
    let opts = SaveOptions { source: "user", force: false };
    let a = "memorycastle/journal/2026-12-20-a.md";
    let b = "memorycastle/journal/2026-12-21-b.md";
    store::save_note(&mut conn, &proj, a, "# A\nDate: 2026-12-20\n\n## Decision\nChoice A.\n", &opts).unwrap();
    store::save_note(&mut conn, &proj, b, "# B\nDate: 2026-12-21\nSupersedes: 2026-12-20-a.md\n\n## Decision\nChoice B.\n", &opts).unwrap();

    // A attempting to supersede B creates cycle A -> B -> A.
    let err = store::save_note(&mut conn, &proj, a, "# A\nDate: 2026-12-20\nSupersedes: 2026-12-21-b.md\n\n## Decision\nChoice A reversed.\n", &opts).unwrap_err();
    assert!(err.to_string().contains("MCJ005"), "expected MCJ005 cycle error: {err}");

    // Self-supersession rejected.
    let err2 = store::save_note(&mut conn, &proj, a, "# A\nDate: 2026-12-20\nSupersedes: 2026-12-20-a.md\n\n## Decision\nChoice A.\n", &opts).unwrap_err();
    assert!(err2.to_string().contains("MCJ005"), "expected MCJ005 self error: {err2}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn merge_queries_preserves_verified_identifier_regardless_of_wording_order() {
    let (mut conn, proj, dir) = setup("p1_merge");
    let opts = SaveOptions { source: "user", force: false };
    let proof = "memorycastle/journal/2026-10-31-rushfs-path-proof.md";
    let prewarm = "memorycastle/journal/2026-11-02-media-prewarm-and-reuse.md";
    store::save_note(
        &mut conn,
        &proj,
        proof,
        "# RUSH-FS streams carry data only after peer reply\nDate: 2026-10-31\n\n## Decision\nRequire receiver `CTRL_PROBE` before RUSH-FS sends data.\n",
        &opts,
    )
    .unwrap();
    store::save_note(
        &mut conn,
        &proj,
        prewarm,
        "# Media sends reuse a warm session\nDate: 2026-11-02\n\n## Decision\nReuse a warm session on the same network for media sends.\n",
        &opts,
    )
    .unwrap();

    let scope = Scope::single(proj.id);
    let sopts = SearchOptions { k: 5, mode: Mode::Keyword, working: Vec::new() };
    let mut tech = search::search(&conn, &scope, "CTRL_PROBE", &sopts, ModelSource::None).unwrap().0;
    let mut everyday = search::search(&conn, &scope, "same network media", &sopts, ModelSource::None).unwrap().0;
    // Simulate static-space scoring where the proof note has verified CTRL_PROBE
    // identifier evidence AND higher Z-score, while `prewarm` has slightly higher
    // raw confidence crossing a 0.75 quarter boundary.
    assert!(!tech.is_empty() && !everyday.is_empty());
    tech[0].trace.cosine = Some(0.58);
    tech[0].trace.identifier = true;
    tech[0].trace.judged = 0.74;
    tech[0].trace.confidence = 0.74;
    tech[0].trace.score = 9.0;

    everyday[0].trace.cosine = Some(0.63);
    everyday[0].trace.identifier = false;
    everyday[0].trace.judged = 0.81;
    everyday[0].trace.confidence = 0.81;
    everyday[0].trace.score = 8.1;

    let fwd = search::merge_queries_with(vec![tech.clone(), everyday.clone()], 5, true);
    let rev = search::merge_queries_with(vec![everyday, tech], 5, true);
    assert_eq!(fwd[0].path, proof, "tech-first must put proof note #1");
    assert_eq!(rev[0].path, proof, "everyday-first + --also tech must also put proof note #1");

    let _ = std::fs::remove_dir_all(&dir);
}
