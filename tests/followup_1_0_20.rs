use memorycastle::code;
use memorycastle::db;

#[test]
fn p0_acvp_deletion_rejects_non_acvp_roundtrip_on_clean_and_incremental_index() {
    let tmp = std::env::temp_dir().join(format!("mc_1020_acvp_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("crates/pq-fips203/tests")).unwrap();

    let with_encap = "\
#[test]
fn acvp_encapsulation() {
    let rows = cases(\"vectors/acvp_mlkem1024_encaps.txt\", 4);
    let (c, k) = encaps_internal(&rows);
    assert_eq!(c, k);
}

#[test]
fn acvp_encapsulation_key_check() {
    let rows = cases(\"vectors/acvp_mlkem1024_ek_check.txt\", 2);
    assert!(ek.is_canonical());
}
";
    let without_encap = "\
#[test]
fn acvp_encapsulation_key_check() {
    let rows = cases(\"vectors/acvp_mlkem1024_ek_check.txt\", 2);
    assert!(ek.is_canonical());
}
";
    // Non-ACVP round-trip test calling encaps_internal must NOT substitute for ACVP suite.
    let kat_file = tmp.join("crates/pq-fips203/tests/fips203_kat.rs");
    std::fs::write(
        &kat_file,
        "\
#[test]
fn test_ml_kem_1024_roundtrip_deterministic() {
    let (c, k) = encaps_internal(&ek);
    assert_eq!(c, k);
}
",
    ).unwrap();
    let acvp_file = tmp.join("crates/pq-fips203/tests/acvp_mlkem.rs");
    std::fs::write(&acvp_file, with_encap).unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('AcvpProv', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    // Baseline positive control.
    let r1 = code::explore_with_root(&conn, pid, Some(&tmp), "Which ACVP test covers ML-KEM-1024 encapsulation?", 4, true).unwrap();
    assert!(!r1.abstained);
    assert_eq!(r1.nodes[0].name, "acvp_encapsulation");

    // Incremental deletion via code::refresh -> must abstain (no key_check, no roundtrip test).
    std::fs::write(&acvp_file, without_encap).unwrap();
    code::refresh(&mut conn, pid, &tmp).unwrap();
    let r_inc = code::explore_with_root(&conn, pid, Some(&tmp), "Which ACVP test covers ML-KEM-1024 encapsulation?", 4, true).unwrap();
    assert!(r_inc.abstained, "incremental delete should abstain, got {r_inc:?}");
    assert!(r_inc.nodes.is_empty());

    // Clean index with deletion still abstains.
    let mut clean_conn = db::open_memory().unwrap();
    clean_conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('AcvpProv', '[]', 1)", []).unwrap();
    let cpid = clean_conn.last_insert_rowid();
    code::index(&mut clean_conn, cpid, &tmp).unwrap();
    let r_clean = code::explore_with_root(&clean_conn, cpid, Some(&tmp), "Which ACVP test covers ML-KEM-1024 encapsulation?", 4, true).unwrap();
    assert!(r_clean.abstained, "clean index without acvp test should abstain, got {r_clean:?}");

    // Restore positive control.
    std::fs::write(&acvp_file, with_encap).unwrap();
    code::refresh(&mut conn, pid, &tmp).unwrap();
    let r_rest = code::explore_with_root(&conn, pid, Some(&tmp), "Which ACVP test covers ML-KEM-1024 encapsulation?", 4, true).unwrap();
    assert!(!r_rest.abstained);
    assert_eq!(r_rest.nodes[0].name, "acvp_encapsulation");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn p0_progress_drop_completion_marker_audiorecord_and_rekey_controls() {
    let tmp = std::env::temp_dir().join(format!("mc_1020_field_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("crates/mobile-core/src")).unwrap();
    std::fs::create_dir_all(tmp.join("apps/android/app/src/main/java/call")).unwrap();
    std::fs::create_dir_all(tmp.join("apps/android/app/src/main/java/ui/media")).unwrap();

    std::fs::write(
        tmp.join("crates/mobile-core/src/rush_data.rs"),
        "\
/// The progress handle of the RUSH-FS receive running for object_id.
pub fn rush_rx_progress(object_id: &str) -> Option<String> { Some(object_id.to_string()) }
pub fn is_rush_transfer_in_progress(object_id: &str) -> bool { !object_id.is_empty() }
pub fn active_rush_receive_ids() -> Vec<String> { Vec::new() }
impl RxProgressRegistration {
    fn drop(&mut self) {}
}
#[test]
fn a_new_receive_voids_an_earlier_finish() {
    assert!(true);
}
",
    ).unwrap();
    std::fs::write(
        tmp.join("crates/mobile-core/src/sync_receive.rs"),
        "\
#[test]
fn server_reference_obligations_advance_only_fetch_and_require_a_later_clear_proof() {
    assert!(true);
}
",
    ).unwrap();
    std::fs::write(
        tmp.join("crates/mobile-core/src/media_ffi.rs"),
        "\
pub fn active_inbound_media_ids() -> Vec<String> {
    crate::rush_data::active_rush_receive_ids()
}
",
    ).unwrap();
    std::fs::write(
        tmp.join("crates/mobile-core/src/hybrid_session.rs"),
        "\
impl HybridSessionManager {
    pub fn pending_rekey_controls(&self) -> Vec<u8> { Vec::new() }
}
",
    ).unwrap();
    std::fs::write(
        tmp.join("crates/mobile-core/src/ams_lite_backend.rs"),
        "\
impl ExperimentalAmsLiteBackend {
    pub fn load_ratchet(&self) -> Option<u8> { None }
}
#[test]
fn restart_replays_pending_but_consumed_duplicates_do_not_resurrect() {
    let b = ExperimentalAmsLiteBackend {};
    let _ = b.load_ratchet();
    assert!(true);
}
",
    ).unwrap();
    std::fs::write(
        tmp.join("apps/android/app/src/main/java/call/RushAudioDevice.kt"),
        "\
class RushAudioDevice {
    private fun captureLoop(record: AudioRecord) {}
}
",
    ).unwrap();
    std::fs::write(
        tmp.join("apps/android/app/src/main/java/ui/media/VoicePlayerCoordinator.kt"),
        "\
class VoicePlayerCoordinator {
    suspend fun getOrExtractWaveform(objectId: String) {}
}
",
    ).unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('FieldDemo', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    // Task 2: rush_rx_progress beats RxProgressRegistration::drop.
    let r_prog = code::explore(&conn, pid, "Which mobile function returns RUSH receive progress?", 4).unwrap();
    assert_eq!(r_prog.nodes[0].name, "rush_rx_progress");

    // Task 3: peer-to-peer does not falsely abstain when transfer exists.
    let r_p2p = code::explore(&conn, pid, "How do we know if a peer-to-peer transfer is still running?", 4).unwrap();
    assert!(!r_p2p.abstained, "{r_p2p:?}");

    // Task 20: a_new_receive_voids_an_earlier_finish beats unrelated sync_receive test.
    let r_void = code::explore_with_root(&conn, pid, Some(&tmp), "Which test checks that starting a new RUSH receive clears a previous completion marker?", 4, true).unwrap();
    assert_eq!(r_void.nodes[0].name, "a_new_receive_voids_an_earlier_finish");

    // Task 21: AudioRecord compound phrase selects captureLoop over getOrExtractWaveform.
    let r_cap = code::explore(&conn, pid, "Where does the Android voice call read microphone samples from AudioRecord into a frame?", 4).unwrap();
    assert_eq!(r_cap.nodes[0].name, "RushAudioDevice::captureLoop");

    // PQ row 11: pending_rekey_controls beats load_ratchet.
    let r_rekey = code::explore(&conn, pid, "Where does mobile reload pending rekey controls after restart?", 4).unwrap();
    assert_eq!(r_rekey.nodes[0].name, "HybridSessionManager::pending_rekey_controls");

    // Task 19: broader caller note surfaces 1-hop RUSH callee.
    let note = code::broader_caller_callee_note(
        &conn, pid, "crates/mobile-core/src/media_ffi.rs", "active_inbound_media_ids",
        "Where does mobile list the IDs of active incoming RUSH file transfers?",
    ).unwrap();
    assert!(note.contains("active_rush_receive_ids"), "{note}");

    // Symbol overlap guards against lower-relevance journal overrides.
    assert!(
        code::symbol_query_overlap("Where does the app wait with a timeout for a RUSH file transfer to finish?", "wait_for_rush_transfer_completion")
            > code::symbol_query_overlap("Where does the app wait with a timeout for a RUSH file transfer to finish?", "execute_rush_receiver")
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
