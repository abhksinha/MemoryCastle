use memorycastle::code;
use memorycastle::db;

#[test]
fn p0_encapsulation_deletion_rejects_key_check_sibling_and_restores() {
    let tmp = std::env::temp_dir().join(format!("mc_1019_del_{}", std::process::id()));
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
    let file = tmp.join("crates/pq-fips203/tests/acvp_mlkem.rs");
    std::fs::write(&file, with_encap).unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('PqDel', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    let r1 = code::explore_with_root(&conn, pid, Some(&tmp), "Which ACVP test covers ML-KEM-1024 encapsulation?", 4, true).unwrap();
    assert!(!r1.abstained);
    assert_eq!(r1.nodes[0].name, "acvp_encapsulation");

    // Incremental deletion: only key_check remains -> must abstain rather than returning key_check.
    std::fs::write(&file, without_encap).unwrap();
    code::index(&mut conn, pid, &tmp).unwrap();
    let r2 = code::explore_with_root(&conn, pid, Some(&tmp), "Which ACVP test covers ML-KEM-1024 encapsulation?", 4, true).unwrap();
    assert!(r2.abstained, "expected abstention when encapsulation test is deleted, got {r2:?}");
    assert!(r2.nodes.is_empty());

    // Restore: original test returns.
    std::fs::write(&file, with_encap).unwrap();
    code::index(&mut conn, pid, &tmp).unwrap();
    let r3 = code::explore_with_root(&conn, pid, Some(&tmp), "Which ACVP test covers ML-KEM-1024 encapsulation?", 4, true).unwrap();
    assert!(!r3.abstained);
    assert_eq!(r3.nodes[0].name, "acvp_encapsulation");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn p0_siggen_vs_sigver_and_cases_run_test_intent() {
    let tmp = std::env::temp_dir().join(format!("mc_1019_sig_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("crates/pq-fips204/src")).unwrap();
    std::fs::create_dir_all(tmp.join("crates/pq-fips204/tests")).unwrap();

    std::fs::write(
        tmp.join("crates/pq-fips204/src/mldsa.rs"),
        "pub fn verify(msg: &[u8]) -> bool { !msg.is_empty() }\n",
    ).unwrap();
    std::fs::write(
        tmp.join("crates/pq-fips204/tests/acvp_mldsa.rs"),
        "\
#[test]
fn acvp_sigver_external_pure() {
    assert!(verify(b\"ok\"));
}

#[test]
fn acvp_siggen_external_pure() {
    let sig = sign_internal(b\"ok\");
    assert!(!sig.is_empty());
}
",
    ).unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('SigDemo', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    assert!(code::query_wants_test_artifact("Where are the ACVP ML-DSA signature verification cases run?"));

    let r_ver = code::explore_with_root(&conn, pid, Some(&tmp), "Where are the ACVP ML-DSA signature verification cases run?", 4, true).unwrap();
    assert_eq!(r_ver.nodes[0].name, "acvp_sigver_external_pure");

    let r_gen = code::explore_with_root(&conn, pid, Some(&tmp), "Which test runs the ACVP ML-DSA external pure signature generation vectors?", 4, true).unwrap();
    assert_eq!(r_gen.nodes[0].name, "acvp_siggen_external_pure");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn p0_kotlin_test_detection_test_to_impl_and_weak_evidence_abstention() {
    let tmp = std::env::temp_dir().join(format!("mc_1019_kt_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("apps/android/app/src/main/java/call")).unwrap();
    std::fs::create_dir_all(tmp.join("apps/android/app/src/test/java/call")).unwrap();
    std::fs::create_dir_all(tmp.join("crates/backup")).unwrap();

    std::fs::write(
        tmp.join("apps/android/app/src/main/java/call/VideoCaptureFps.kt"),
        "internal fun selectVideoFps(ranges: List<Int>): Int = ranges.first()\n",
    ).unwrap();
    std::fs::write(
        tmp.join("apps/android/app/src/test/java/call/VideoCaptureFpsTest.kt"),
        "\
class VideoCaptureFpsTest {
    @Test fun onlySupportedCeilingsAndPreferFixedCadence() {
        val picked = selectVideoFps(listOf(30))
        assertEquals(30, picked)
    }
}
",
    ).unwrap();
    std::fs::write(
        tmp.join("apps/android/app/src/test/java/call/VideoEncoderRateTest.kt"),
        "\
class VideoEncoderRateTest {
    @Test fun measuredSamsungOvershootConvergesWithoutIncreasingNetworkBudget() {
        assertTrue(true)
    }
}
",
    ).unwrap();
    std::fs::write(
        tmp.join("crates/backup/passkey.rs"),
        "pub fn prf_output() -> u8 { 0 }\n",
    ).unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('KtDemo', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    // Behavior question follows test -> implementation edge.
    let r_fps = code::explore_with_root(&conn, pid, Some(&tmp), "Where does Android select video capture FPS from supported ranges?", 4, true).unwrap();
    assert!(!r_fps.abstained);
    assert_eq!(r_fps.nodes[0].name, "selectVideoFps");

    // Test question keeps Kotlin test primary.
    let r_enc = code::explore_with_root(&conn, pid, Some(&tmp), "Which video encoder test checks Samsung overshoot converges without increasing network budget?", 4, true).unwrap();
    assert!(!r_enc.abstained);
    assert!(r_enc.nodes[0].name.ends_with("measuredSamsungOvershootConvergesWithoutIncreasingNetworkBudget"), "{r_enc:?}");

    // Weak-evidence query must abstain rather than returning prf_output.
    let r_weak = code::explore_with_root(&conn, pid, Some(&tmp), "Where does a Bluetooth headset become an audio output choice on Android calls?", 4, true).unwrap();
    assert!(r_weak.abstained, "expected abstention on weak evidence, got {r_weak:?}");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn p1_routing_ignores_storage_helpers_without_outbound_evidence() {
    let tmp = std::env::temp_dir().join(format!("mc_1019_route_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("crates/server/src/storage")).unwrap();

    std::fs::write(
        tmp.join("crates/server/src/storage/message_shadow.rs"),
        "pub fn durable_message(id: u64) -> u64 { id }\n",
    ).unwrap();
    std::fs::write(
        tmp.join("crates/server/src/storage/hot_state.rs"),
        "impl HotStateStore { pub fn set_route(&mut self, id: u64) {} }\n",
    ).unwrap();
    std::fs::write(
        tmp.join("crates/server/src/supervisor.rs"),
        "\
pub fn send_to(dest: u64) {}
pub fn run_post_commit_fanout_worker(items: Vec<u64>) {
    for id in items { send_to(id); }
}
",
    ).unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('RouteDemo', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    let r1 = code::explore(&conn, pid, "Who routes persisted messages to connected recipients?", 4).unwrap();
    assert_eq!(r1.nodes[0].name, "run_post_commit_fanout_worker");

    let r2 = code::explore(&conn, pid, "Where does the server route a message after it is stored successfully?", 4).unwrap();
    assert_eq!(r2.nodes[0].name, "run_post_commit_fanout_worker");

    let _ = std::fs::remove_dir_all(&tmp);
}
