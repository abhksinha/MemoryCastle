use memorycastle::code;
use memorycastle::db;

#[test]
fn p0_journal_override_preserves_requested_action_with_unrelated_names() {
    // Predicate question must NOT allow a start/lifecycle mutator override.
    let (allow_p, why_p) = code::journal_override_decision(
        "How do we know if a background sync job is still running?",
        "is_sync_job_active",
        "startSyncWorker",
    );
    assert!(!allow_p, "expected predicate override blocked, got {why_p}");
    assert!(why_p.contains("action_mismatch"), "{why_p}");

    // Opposite control: asking how to start must NOT allow a predicate override.
    let (allow_s, why_s) = code::journal_override_decision(
        "How to start the background sync worker?",
        "startSyncWorker",
        "is_sync_job_active",
    );
    assert!(!allow_s, "expected mutator override blocked, got {why_s}");

    // Positive control: compatible action allows a relevant journal to resolve ambiguity.
    let (allow_ok, why_ok) = code::journal_override_decision(
        "Which upload handler processes large attachments?",
        "uploadAttachmentLegacy",
        "uploadAttachmentChunked",
    );
    assert!(allow_ok, "expected compatible override allowed, got {why_ok}");
}

#[test]
fn p0_permission_decision_vs_capture_loop_and_camera_and_playout() {
    let tmp = std::env::temp_dir().join(format!("mc_1032_perm_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("apps/android/call")).unwrap();
    std::fs::write(
        tmp.join("apps/android/call/AccessGate.kt"),
        r#"
class AccessPermissionController {
    fun canUseAudio(): Boolean {
        return checkPermission("RECORD_AUDIO")
    }
    fun canUseVideo(): Boolean {
        return checkPermission("CAMERA")
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        tmp.join("apps/android/call/MediaDevice.kt"),
        r#"
class MediaDevice {
    fun captureAudioLoop() {
        val rec = AudioRecord("RECORD_AUDIO", "microphone")
        val _ = rec
    }
    fun playoutAudioLoop() {
        val out = AudioTrack("microphone", "frame")
        val _ = out
    }
}
"#,
    )
    .unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('PermDemo', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    let r_mic = code::explore(&conn, pid, "Which Android call permission check tests RECORD_AUDIO for the microphone?", 4).unwrap();
    assert_eq!(r_mic.nodes[0].name, "AccessPermissionController::canUseAudio", "{r_mic:?}");

    let r_cam = code::explore(&conn, pid, "Which Android call permission check tests CAMERA for the camera?", 4).unwrap();
    assert_eq!(r_cam.nodes[0].name, "AccessPermissionController::canUseVideo", "{r_cam:?}");

    let r_loop = code::explore(&conn, pid, "Which Android call loop reads microphone frames?", 4).unwrap();
    assert_eq!(r_loop.nodes[0].name, "MediaDevice::captureAudioLoop", "{r_loop:?}");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn p1_wifi_hd_negation_second_call_and_unified_transform() {
    let tmp = std::env::temp_dir().join(format!("mc_1032_p1_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("apps/android/test/call")).unwrap();
    std::fs::create_dir_all(tmp.join("apps/android/call")).unwrap();
    std::fs::create_dir_all(tmp.join("crates/relay/src")).unwrap();

    std::fs::write(
        tmp.join("apps/android/test/call/StreamQualityTest.kt"),
        r#"
class StreamQualityTest {
    @Test fun defaultWifiRestrictsTo720pWhenHdNotRequested() {
        assert(true)
    }
    @Test fun wifiPromotesTo1080pWhenBitrateIsSustainedAndHdRequested() {
        assert(true)
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        tmp.join("apps/android/test/call/MicStateTest.kt"),
        r#"
class MicStateTest {
    @Test fun replacementCallStartsWithoutOldMuteSources() {
        assert(true)
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        tmp.join("crates/relay/src/admission.rs"),
        r#"
#[test]
fn per_route_audio_is_capped_at_64_kib_per_second() {
    assert!(true);
}
"#,
    )
    .unwrap();
    std::fs::write(
        tmp.join("apps/android/call/VideoTransform.kt"),
        r#"
class VideoTransform {
    fun corners(rotation: Int, mirror: Boolean) {}
}
class VideoController {
    fun rotation(): Int { return 0 }
}
"#,
    )
    .unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('P1Demo', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    let r_wifi = code::explore(&conn, pid, "Which test makes sure a video call on Wi-Fi stays at 720p unless the caller requests HD?", 4).unwrap();
    assert_eq!(r_wifi.nodes[0].name, "StreamQualityTest::defaultWifiRestrictsTo720pWhenHdNotRequested", "{r_wifi:?}");

    let r_sec = code::explore(&conn, pid, "Which test makes sure a second call starts with a clean microphone state after the previous call was muted?", 4).unwrap();
    assert_eq!(r_sec.nodes[0].name, "MicStateTest::replacementCallStartsWithoutOldMuteSources", "{r_sec:?}");

    let r_rot = code::explore(&conn, pid, "Where is mirroring and rotation calculated for the video call picture?", 4).unwrap();
    assert_eq!(r_rot.nodes[0].name, "VideoTransform::corners", "{r_rot:?}");

    let _ = std::fs::remove_dir_all(&tmp);
}
