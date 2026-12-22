use memorycastle::code::{self, OutcomeKind};
use memorycastle::db;

#[test]
fn p0_actor_and_event_handoff_survives_reordering_and_renaming() {
    let tmp = std::env::temp_dir().join(format!("mc_1017_p0_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src")).unwrap();

    // Intentionally put sender MessageAccepted FIRST and helper deliver_to_peer
    // with renamed locals (`ev`, `gw`, `row`) so no position/name shortcut works.
    std::fs::write(
        tmp.join("src/supervisor.rs"),
        "\
pub fn deliver_to_peer(&self, gw: &Gateway) -> bool {
    let ev = OutboundEvent::Push(bytes);
    let ok = gw.send_to(&self.recipient_id, ev.clone());
    gw.send_to_except(&self.sender_id, self.origin_sess, ev);
    ok
}

pub fn dispatch_worker(batch: Vec<Entry>, gw: &Gateway) {
    for entry in batch {
        if !entry.durable {
            continue;
        }
        if entry.inbox_sequence != 0 {
            gw.send_to(
                &entry.sender_id,
                OutboundEvent::MessageAccepted {
                    id: entry.id,
                },
            );
            let _ = entry.deliver_to_peer(gw);
        }
    }
}
",
    ).unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('ActorProj', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    // 1. Recipient push follows 1-hop helper and cites both call sites.
    let rec = code::resolve_outbound_handoff(
        &conn, pid, Some(&tmp), "src/supervisor.rs", "dispatch_worker",
        "Where does the server push committed messages to recipients?",
    ).unwrap();
    assert!(rec.contains("deliver_to_peer"), "{rec}");
    assert!(rec.contains("send_to (src/supervisor.rs:3)"), "{rec}");
    assert!(rec.contains("recipient_id"), "{rec}");
    assert!(rec.contains("OutboundEvent::Push"), "{rec}");
    assert!(rec.contains("does not establish receipt"), "{rec}");

    // 2. Sender acceptance returns direct MessageAccepted send.
    let acc = code::resolve_outbound_handoff(
        &conn, pid, Some(&tmp), "src/supervisor.rs", "dispatch_worker",
        "Which code sends MessageAccepted to the sender after commit?",
    ).unwrap();
    assert!(acc.contains("send_to (src/supervisor.rs:14)"), "{acc}");
    assert!(acc.contains("sender_id"), "{acc}");
    assert!(acc.contains("MessageAccepted"), "{acc}");

    // 3. Other sender sessions follows helper to send_to_except.
    let other = code::resolve_outbound_handoff(
        &conn, pid, Some(&tmp), "src/supervisor.rs", "dispatch_worker",
        "Where does the server sync other sender sessions after commit?",
    ).unwrap();
    assert!(other.contains("deliver_to_peer"), "{other}");
    assert!(other.contains("send_to_except"), "{other}");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn p0_condition_classifier_and_guard_reports_cover_all_five_rows() {
    assert_eq!(code::classify_outcome_query("In a mixed batch, are non-durable messages sent if another message committed?"), OutcomeKind::MixedBatch);
    assert_eq!(code::classify_outcome_query("Where does the server route a persisted message if its inbox sequence is zero?"), OutcomeKind::ZeroInboxSeq);
    assert_eq!(code::classify_outcome_query("Where does the server route messages when the commit outcome is unknown?"), OutcomeKind::Unknown);
    assert_eq!(code::classify_outcome_query("Where does the server route messages if the database write did not succeed?"), OutcomeKind::Failure);
    assert_eq!(code::classify_outcome_query("What stops message delivery when the write rolls back?"), OutcomeKind::Failure);
    assert_eq!(code::classify_outcome_query("Where does the server push committed messages to recipients?"), OutcomeKind::Success);
}
