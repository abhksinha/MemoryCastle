use memorycastle::code;
use memorycastle::db;
use memorycastle::discovery;
use memorycastle::embed::{self, HashEmbedder};

#[test]
fn permission_check_tests_constant_is_not_a_test_artifact_query() {
    assert!(!code::query_wants_test_artifact(
        "Which Android call permission check tests RECORD_AUDIO for the microphone?"
    ));
    assert!(code::query_wants_test_artifact(
        "Which test checks that a replacement call starts without old mute sources?"
    ));
}

#[test]
fn mirror_vs_rotation_and_state_and_missing_anchor_test_ranking() {
    let tmp = std::env::temp_dir().join(format!("mc_1031_rank_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("apps/android/call")).unwrap();
    std::fs::create_dir_all(tmp.join("apps/android/status")).unwrap();
    std::fs::create_dir_all(tmp.join("apps/android/test/call")).unwrap();
    std::fs::create_dir_all(tmp.join("apps/android/test/push")).unwrap();
    std::fs::create_dir_all(tmp.join("src")).unwrap();

    std::fs::write(
        tmp.join("apps/android/call/CallMuteState.kt"),
        r#"
data class CallMuteState(val userMuted: Boolean, val platformMuted: Boolean)
class CallStore {
    fun toggleMute() {}
    fun setAudioMuted(m: Boolean) {}
}
"#,
    )
    .unwrap();
    std::fs::write(
        tmp.join("apps/android/test/call/CallMuteStateTest.kt"),
        r#"
class CallMuteStateTest {
    @Test fun replacementCallStartsWithoutOldMuteSources() {
        assert(true)
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        tmp.join("apps/android/test/push/CallWakeStoreTest.kt"),
        r#"
class CallWakeStoreTest {
    @Test fun failedAdmissionKeepsWakeAndOldClaimCannotClearReplacement() {
        assert(true)
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        tmp.join("apps/android/test/call/VideoTransformTest.kt"),
        r#"
class VideoTransformTest {
    // verifies mirrored image swaps left and right
    @Test fun mirrorFlipsXAxisWhilePreservingYAxis() {
        assert(true)
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        tmp.join("apps/android/status/StatusEditsTest.kt"),
        r#"
class StatusEditsTest {
    @Test fun clockwiseTurnPutsTheBottomLeftAtTheTopLeft() {
        assert(true)
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        tmp.join("src/main.rs"),
        r#"
pub fn dispatch_engine(guarded_direct_lowering: bool, oracle_engine: bool) -> bool {
    guarded_direct_lowering && oracle_engine
}
pub fn other_helper() {}
"#,
    )
    .unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('Fix1031', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    let r_state = code::explore(&conn, pid, "Where is call mute state represented?", 4).unwrap();
    assert_eq!(r_state.nodes[0].name, "CallMuteState", "{r_state:?}");

    let r_mute_test = code::explore(&conn, pid, "Which test checks that a replacement call starts without old mute sources?", 4).unwrap();
    assert_eq!(r_mute_test.nodes[0].name, "CallMuteStateTest::replacementCallStartsWithoutOldMuteSources", "{r_mute_test:?}");

    let r_mirror = code::explore(&conn, pid, "Which video call test checks that a mirrored image swaps left and right?", 4).unwrap();
    assert_eq!(r_mirror.nodes[0].name, "VideoTransformTest::mirrorFlipsXAxisWhilePreservingYAxis", "{r_mirror:?}");

    let r_sel = code::explore(&conn, pid, "Where does the CLI select between guarded direct lowering and the oracle engine?", 4).unwrap();
    assert_eq!(r_sel.nodes[0].name, "dispatch_engine", "{r_sel:?}");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn embed_code_defs_report_and_status_and_drop_stage() {
    let tmp = std::env::temp_dir().join(format!("mc_1031_diag_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src")).unwrap();
    std::fs::write(
        tmp.join("src/lib.rs"),
        r#"
pub fn alpha_one() -> u32 { 1 }
pub fn beta_two() -> u32 { 2 }
pub fn gamma_three() -> u32 { 3 }
"#,
    )
    .unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('DiagDemo', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    let sdef = HashEmbedder::space_def(64);
    let space = embed::ensure_code_space(&conn, &sdef).unwrap();
    let mut emb = HashEmbedder { dims: 64 };

    let r1 = discovery::embed_code_defs_report(&mut conn, pid, &space, &mut emb, Some(2)).unwrap();
    assert_eq!(r1.embedded, 2);
    assert_eq!(r1.pending_remaining, 1);

    let r2 = discovery::embed_code_defs_report(&mut conn, pid, &space, &mut emb, None).unwrap();
    assert_eq!(r2.embedded, 1);
    assert_eq!(r2.pending_remaining, 0);

    let (lbl, idx, tot) = discovery::code_vector_status(&conn, pid).unwrap();
    assert_eq!(idx, 3);
    assert_eq!(tot, 3);
    assert!(lbl.contains("hash"), "{lbl}");

    let cases = vec![
        discovery::CodeEvalCase {
            query: "alpha_one".into(),
            target: "alpha_one".into(),
            alternatives: vec![],
            file: String::new(),
            category: "symbol".into(),
        },
        discovery::CodeEvalCase {
            query: "missing wasm browser compiler".into(),
            target: "wasm_compile".into(),
            alternatives: vec![],
            file: String::new(),
            category: "plain".into(),
        },
    ];
    let rep = discovery::eval_code_discovery_detailed(&conn, pid, Some(&tmp), &cases, true).unwrap();
    assert_eq!(rep.details[0].drop_stage.as_deref(), Some("hit_at_1"));
    assert_eq!(rep.details[1].drop_stage.as_deref(), Some("concept_missing_abstained"));

    let _ = std::fs::remove_dir_all(&tmp);
}
