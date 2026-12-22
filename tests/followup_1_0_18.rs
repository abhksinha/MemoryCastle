use memorycastle::code::{self, OutcomeKind};
use memorycastle::db;

#[test]
fn p0_test_discovery_prefers_matching_test_separates_algorithms_and_abstains_on_deletion() {
    let tmp = std::env::temp_dir().join(format!("mc_1018_pq_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("crates/pq-fips203/src")).unwrap();
    std::fs::create_dir_all(tmp.join("crates/pq-fips203/tests")).unwrap();
    std::fs::create_dir_all(tmp.join("crates/pq-fips204/src")).unwrap();
    std::fs::create_dir_all(tmp.join("crates/pq-fips204/tests")).unwrap();
    std::fs::create_dir_all(tmp.join("apps/ui")).unwrap();

    std::fs::write(
        tmp.join("crates/pq-fips203/src/kem.rs"),
        "\
pub fn encapsulation_check(key: &[u8]) -> bool { !key.is_empty() }
pub fn is_consistent(a: &[u8], b: &[u8]) -> bool { a == b }
",
    ).unwrap();
    std::fs::write(
        tmp.join("crates/pq-fips203/tests/acvp_mlkem.rs"),
        "\
#[test]
fn acvp_encapsulation() {
    assert!(true);
}
",
    ).unwrap();
    std::fs::write(
        tmp.join("crates/pq-fips204/src/mldsa.rs"),
        "\
pub fn verify_signature(msg: &[u8], sig: &[u8]) -> bool { !msg.is_empty() && !sig.is_empty() }
",
    ).unwrap();
    std::fs::write(
        tmp.join("crates/pq-fips204/tests/acvp_mldsa.rs"),
        "\
#[test]
fn acvp_sigver_external_pure() {
    assert!(true);
}
",
    ).unwrap();
    std::fs::write(
        tmp.join("crates/pq-fips204/tests/verification_allocations.rs"),
        "\
#[test]
fn verification_allocation_budget() {
    let copies = 0usize;
    assert_eq!(copies, 0);
}
",
    ).unwrap();
    std::fs::write(
        tmp.join("apps/ui/cards.rs"),
        "\
pub fn verification_success_card() {}
",
    ).unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('PqDemo', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    let r1 = code::explore_with_options(&conn, pid, "Which ACVP test covers ML-KEM-1024 encapsulation?", 4, true).unwrap();
    assert!(!r1.abstained, "{r1:?}");
    assert_eq!(r1.nodes[0].name, "acvp_encapsulation");

    let r2 = code::explore_with_options(&conn, pid, "Which ACVP test verifies ML-DSA-87 signatures?", 4, true).unwrap();
    assert!(!r2.abstained, "{r2:?}");
    assert_eq!(r2.nodes[0].name, "acvp_sigver_external_pure");

    let r3 = code::explore_with_options(&conn, pid, "Which test measures heap allocations during ML-DSA verification?", 4, true).unwrap();
    assert!(!r3.abstained, "{r3:?}");
    assert_eq!(r3.nodes[0].name, "verification_allocation_budget");

    // Algorithm separation helper rejects mismatched PQ standard.
    assert!(code::text_mismatches_pq_standard(
        "Which ACVP test verifies ML-DSA-87 signatures?",
        "crates/pq-fips203/src/kem.rs is_consistent",
    ));
    assert!(!code::text_mismatches_pq_standard(
        "Which ACVP test verifies ML-DSA-87 signatures?",
        "crates/pq-fips204/tests/acvp_mldsa.rs acvp_sigver_external_pure",
    ));

    // Deleting the matching test must produce explicit abstention, not a production or UI fallback.
    std::fs::remove_file(tmp.join("crates/pq-fips203/tests/acvp_mlkem.rs")).unwrap();
    code::index(&mut conn, pid, &tmp).unwrap();
    let r_del = code::explore_with_options(&conn, pid, "Which ACVP test covers ML-KEM-1024 encapsulation?", 4, true).unwrap();
    assert!(r_del.abstained, "expected abstention after deleting matching test, got {r_del:?}");
    assert!(r_del.nodes.is_empty());
    assert!(r_del.explain.unwrap().stop_reason.starts_with("no_matching_test"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn p1_operation_direction_atomic_save_and_rekey_policy() {
    let tmp = std::env::temp_dir().join(format!("mc_1018_ops_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("web/src/storage")).unwrap();
    std::fs::create_dir_all(tmp.join("crates/mobile/src")).unwrap();

    std::fs::write(
        tmp.join("web/src/storage/pq_store.ts"),
        "\
export class PqStore {
  async saveSessionAndDeviceStateAtomic(session: unknown, device: unknown) {}
  async savePeerIdentityAndSession(peer: unknown, session: unknown) {}
  async saveConversationSecurityScheme(id: string, scheme: string) {}
  async getConversationSecurityScheme(id: string) { return id; }
}
",
    ).unwrap();
    std::fs::write(
        tmp.join("crates/mobile/src/hybrid_session.rs"),
        "\
impl HybridSessionManager {
    pub fn accept_rekey_proposal(&mut self) {}
}
fn rekey_due(messages: u64, last_rekey: u64, now: u64) -> bool { messages > 0 || now > last_rekey }
#[test]
fn rekey_policy_uses_message_or_time_boundary() {
    assert!(rekey_due(1, 0, 0));
}
",
    ).unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('OpsDemo', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    let r_read = code::explore(&conn, pid, "Where does PqStore load the saved conversation security scheme?", 4).unwrap();
    assert_eq!(r_read.nodes[0].name, "PqStore::getConversationSecurityScheme");

    let r_atomic = code::explore(&conn, pid, "Where does the web client save a PQ session and device state atomically?", 4).unwrap();
    assert_eq!(r_atomic.nodes[0].name, "PqStore::saveSessionAndDeviceStateAtomic");

    let r_due = code::explore(&conn, pid, "Which mobile hybrid session function checks message count and elapsed time before rekeying?", 4).unwrap();
    assert_eq!(r_due.nodes[0].name, "rekey_due");

    let r_test = code::explore(&conn, pid, "Find the mobile test for message count and elapsed time rekey thresholds.", 4).unwrap();
    assert_eq!(r_test.nodes[0].name, "rekey_policy_uses_message_or_time_boundary");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn p0_live_delivered_caller_scoping_and_ambiguous_two_path_dispatch() {
    let tmp = std::env::temp_dir().join(format!("mc_1018_guards_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("crates/server/src")).unwrap();

    std::fs::write(
        tmp.join("crates/server/src/supervisor.rs"),
        "\
pub fn complete_ordered(mut item: Row, router: &Router) {
    item.live_delivered = item.route_push(router, 1);
}

pub fn route_push(&self, router: &Router, now_ms: u64) -> bool {
    let event = OutboundEvent::Push(now_ms);
    let delivered = router.send_to(&self.recipient_id, event.clone());
    router.send_to_except(&self.sender_id, self.sender_session_id, event);
    delivered
}

pub fn run_post_commit_fanout_worker(items: Vec<Outcome>, router: &Router) {
    for outcome in items {
        if !outcome.durable {
            continue;
        }
        let item = outcome.row;
        if outcome.inbox_sequence != 0 {
            let delivered = item.live_delivered || item.route_push(router, 2);
            let _ = delivered;
            router.send_to(&item.sender_id, OutboundEvent::MessageAccepted { id: item.id });
        }
    }
}
",
    ).unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('GuardDemo', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    // Outcome classification
    assert_eq!(
        code::classify_outcome_query("Does the server push a committed message to its recipient again if it was already delivered live?"),
        OutcomeKind::LiveDelivered,
    );
    assert_eq!(
        code::classify_outcome_query("Which messages are sent when only some items in a batch are durable?"),
        OutcomeKind::MixedBatch,
    );

    // live_delivered short-circuit on worker
    let live = code::analyze_outbound_guards_for_query(
        &conn, pid, Some(&tmp), "crates/server/src/supervisor.rs", "run_post_commit_fanout_worker",
        OutcomeKind::LiveDelivered,
        "Does the server push a committed message to its recipient again if it was already delivered live?",
    ).unwrap();
    assert!(live.summary.contains("when `live_delivered` is true it skips `route_push`"), "{}", live.summary);
    assert!(live.summary.contains("when false it invokes `route_push`"), "{}", live.summary);
    assert!(live.summary.contains("remains separate"), "{}", live.summary);
    assert!(live.summary.contains("does not establish receipt"), "{}", live.summary);

    // Recipient failure check cites BOTH guard AND recipient destination (not sender ACK).
    let fail_rec = code::analyze_outbound_guards_for_query(
        &conn, pid, Some(&tmp), "crates/server/src/supervisor.rs", "run_post_commit_fanout_worker",
        OutcomeKind::Failure,
        "Which code sends messages to online recipients after a failed commit?",
    ).unwrap();
    assert!(fail_rec.summary.contains("!outcome.durable"), "{}", fail_rec.summary);
    assert!(fail_rec.summary.contains("route_push"), "{}", fail_rec.summary);
    assert!(fail_rec.summary.contains("recipient_id"), "{}", fail_rec.summary);
    assert!(!fail_rec.summary.contains("MessageAccepted"), "{}", fail_rec.summary);

    // Helper caller scoping: route_push reports both callers independently without transferring guards.
    let helper_fail = code::analyze_outbound_guards_for_query(
        &conn, pid, Some(&tmp), "crates/server/src/supervisor.rs", "route_push",
        OutcomeKind::Failure,
        "Where does the server route messages if persistence fails?",
    ).unwrap();
    assert!(helper_fail.summary.contains("run_post_commit_fanout_worker"), "{}", helper_fail.summary);
    assert!(helper_fail.summary.contains("!outcome.durable"), "{}", helper_fail.summary);
    assert!(helper_fail.summary.contains("complete_ordered"), "{}", helper_fail.summary);
    assert!(helper_fail.summary.contains("conditions not transferred"), "{}", helper_fail.summary);

    // Ambiguous dispatch query emits two short labeled paths.
    let both = code::resolve_outbound_handoff(
        &conn, pid, Some(&tmp), "crates/server/src/supervisor.rs", "run_post_commit_fanout_worker",
        "Once the database write completes, who forwards the message to connected clients?",
    ).unwrap();
    assert!(both.contains("recipient:"), "{both}");
    assert!(both.contains("sender:"), "{both}");
    assert!(both.contains("MessageAccepted"), "{both}");
    assert!(both.contains("OutboundEvent::Push"), "{both}");

    // "receiving user" maps to recipient push.
    let recv_user = code::resolve_outbound_handoff(
        &conn, pid, Some(&tmp), "crates/server/src/supervisor.rs", "run_post_commit_fanout_worker",
        "Which code delivers a persisted message to the receiving user?",
    ).unwrap();
    assert!(recv_user.contains("route_push"), "{recv_user}");
    assert!(recv_user.contains("recipient_id"), "{recv_user}");
    assert!(!recv_user.contains("MessageAccepted"), "{recv_user}");

    let _ = std::fs::remove_dir_all(&tmp);
}
