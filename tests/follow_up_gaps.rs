use memorycastle::code;
use memorycastle::db;
use memorycastle::store;

#[test]
fn gap1_scoped_quantities_reject_subgroups_and_list_markers_and_isolate_tables() {
    let tmp = std::env::temp_dir().join(format!("mc_gap1_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("bench/scale")).unwrap();

    let md = "\
# DCP chat workload, 19 December 2026

## Workload assumptions
- Seed 42. Of 10,000 connected sessions, 500 target one send/minute,
  150 target five and 50 target twelve.

## Local trial
One 30-second trial per stage.

| Stage | Copies | Delivery p95 ms | Persistence p95 ms | Receipt p95 ms |
|---|---:|---:|---:|---:|
| Social | 4,397 | 16.14 | 59.92 | 18.53 |
| Peak | 4,397 | 14.13 | 67.13 | 17.89 |

## Next experiments
1. Separate send and receive processes.
2. Introduce delayed reads.
3. Increase sessions in steps with longer holds.
";
    std::fs::write(tmp.join("bench/scale/2026-12-19-human-chat.md"), md).unwrap();

    // 10k matches cleanly with ONLY `sessions=10000`
    let ok = store::find_bench_observation(&tmp, "Peak human chat, 10,000 sessions, persistence p95").unwrap();
    assert_eq!(ok.value, "67.13");
    assert_eq!(ok.conditions, "sessions=10000, duration=30s", "{ok:?}");

    // Subgroup (500) and list marker (3) MUST return None!
    for bad in [3, 9, 487, 500] {
        let q = format!("Peak human chat, {bad} sessions, persistence p95");
        assert!(store::find_bench_observation(&tmp, &q).is_none(), "false match for {bad} sessions");
    }

    // Renumber subgroup 500->487 and list item 3->9 -> still rejected!
    let md_renum = md.replace("500 target", "487 target").replace("3. Increase", "9. Increase");
    std::fs::write(tmp.join("bench/scale/2026-12-19-human-chat.md"), md_renum).unwrap();
    for bad in [3, 9, 487, 500] {
        let q = format!("Peak human chat, {bad} sessions, persistence p95");
        assert!(store::find_bench_observation(&tmp, &q).is_none(), "renumbered false match for {bad} sessions");
    }

    // Two real trial tables with different scales in the SAME document must never bleed.
    let md_two = "\
# Dual scale workload

## Trial A
2,000 connected sessions, 30-second trial.

| Stage | Persistence p95 ms |
|---|---:|
| Peak | 21.50 |

## Trial B
50,000 connected sessions, 30-second trial.

| Stage | Persistence p95 ms |
|---|---:|
| Peak | 98.40 |
";
    std::fs::write(tmp.join("bench/scale/2026-12-19-human-chat.md"), md_two).unwrap();
    let a = store::find_bench_observation(&tmp, "Peak persistence p95 at 2,000 sessions").unwrap();
    assert_eq!(a.value, "21.50");
    assert_eq!(a.conditions, "sessions=2000, duration=30s");
    let b = store::find_bench_observation(&tmp, "Peak persistence p95 at 50,000 sessions").unwrap();
    assert_eq!(b.value, "98.40");
    assert_eq!(b.conditions, "sessions=50000, duration=30s");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn gap2_post_commit_paraphrase_prefers_worker_over_ack_helper() {
    let conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('ChatApp', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'crates/server/src/l3_supervisor.rs', X'01', 'rust', 1)", [pid]).unwrap();
    conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'crates/server/src/models.rs', X'02', 'rust', 1)", [pid]).unwrap();
    conn.execute(
        "INSERT INTO code_defs(project_id, path, owner, name, kind, line, end_line, name_words, words) VALUES (?1, 'crates/server/src/l3_supervisor.rs', '', 'run_post_commit_fanout_worker', 'fn', 10, 90, 'run post commit fanout worker', 'server post commit fanout distribute messages recipients')",
        [pid],
    ).unwrap();
    conn.execute(
        "INSERT INTO code_defs(project_id, path, owner, name, kind, line, end_line, name_words, words) VALUES (?1, 'crates/server/src/models.rs', 'MsgLedger', 'try_batch_tick_ack_raw', 'fn', 20, 40, 'try batch tick ack raw', 'server commit message recipient ack helper')",
        [pid],
    ).unwrap();

    let res = code::explore_with_options(
        &conn,
        pid,
        "Where does the backend distribute messages to recipients after committing them?",
        4,
        true,
    ).unwrap();
    assert!(!res.abstained, "{res:?}");
    assert_eq!(res.nodes[0].name, "run_post_commit_fanout_worker", "{res:?}");
}

#[test]
fn gap3_deleted_test_keeps_production_target_and_reports_unknown_coverage() {
    let conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('ChatApp', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'crates/server/src/l3.rs', X'01', 'rust', 1)", [pid]).unwrap();
    conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'crates/server/src/models.rs', X'02', 'rust', 1)", [pid]).unwrap();
    // Many production defs for dcp, fanout, and ack — NO early ACK regression test!
    for i in 0..5 {
        conn.execute(
            "INSERT INTO code_defs(project_id, path, owner, name, kind, line, end_line, name_words, words) VALUES (?1, 'crates/server/src/l3.rs', '', ?2, 'fn', ?3, ?4, 'dcp fanout worker', 'server dcp fanout')",
            rusqlite::params![pid, if i == 0 { "run_post_commit_fanout_worker".to_string() } else { format!("fanout_helper_{i}") }, 10 + i * 5, 14 + i * 5],
        ).unwrap();
        conn.execute(
            "INSERT INTO code_defs(project_id, path, owner, name, kind, line, end_line, name_words, words) VALUES (?1, 'crates/server/src/models.rs', 'MsgLedger', ?2, 'fn', ?3, ?4, 'handle ack', 'server ack ledger')",
            rusqlite::params![pid, format!("ack_method_{i}"), 10 + i * 5, 14 + i * 5],
        ).unwrap();
    }
    let exp = code::explore_with_options(&conn, pid, "Reduce DCP fanout copies without losing acknowledgments", 4, true).unwrap();
    assert!(!exp.abstained, "missing test must NOT abstain when production code exists: {exp:?}");
    assert_eq!(exp.nodes[0].name, "run_post_commit_fanout_worker", "{exp:?}");

    let vp = code::verify_tests_for(
        &conn,
        pid,
        None,
        "run_post_commit_fanout_worker",
        "crates/server/src/l3.rs",
        "Reduce DCP fanout copies without losing acknowledgments",
        2,
    ).unwrap();
    assert!(vp.tests.is_empty(), "{vp:?}");
    assert!(vp.coverage_gap.as_deref().is_some_and(|g| g.starts_with("coverage unknown")), "{vp:?}");
}

#[test]
fn gap4_nl_retrieval_uses_rename_alias_and_fresh_test_evidence() {
    let tmp = std::env::temp_dir().join(format!("mc_gap4_py_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::write(
        tmp.join("courier.py"),
        "\
def parcel_delivery_tracking(courier_id, checkpoint):
    \"\"\"Track parcel delivery checkpoint scan for courier.\"\"\"
    return (courier_id, checkpoint)

def test_parcel_checkpoint():
    assert parcel_delivery_tracking('c1', 'hub') == ('c1', 'hub')
",
    ).unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('PyCourier', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    // Incremental rename: parcel_delivery_tracking -> lookup_consignment (keeping doc & test!)
    std::fs::write(
        tmp.join("courier.py"),
        "\
def lookup_consignment(courier_id, checkpoint):
    \"\"\"Track parcel delivery checkpoint scan for courier.\"\"\"
    return (courier_id, checkpoint)

def test_parcel_checkpoint():
    assert lookup_consignment('c1', 'hub') == ('c1', 'hub')
",
    ).unwrap();
    code::index(&mut conn, pid, &tmp).unwrap();

    let res = code::explore_with_options(&conn, pid, "Parcel delivery tracking", 4, true).unwrap();
    assert!(!res.abstained, "NL retrieval must resolve via rename alias or remaining evidence: {res:?}");
    assert_eq!(res.nodes[0].name, "lookup_consignment", "{res:?}");

    // Clean checkout (fresh store, zero aliases): still discovers lookup_consignment via doc + test!
    let mut clean_conn = db::open_memory().unwrap();
    clean_conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('PyCourierClean', '[]', 1)", []).unwrap();
    let cpid = clean_conn.last_insert_rowid();
    code::index(&mut clean_conn, cpid, &tmp).unwrap();
    let clean_res = code::explore_with_options(&clean_conn, cpid, "Parcel delivery tracking", 4, true).unwrap();
    assert!(!clean_res.abstained, "clean checkout must discover via comments/tests: {clean_res:?}");
    assert_eq!(clean_res.nodes[0].name, "lookup_consignment", "{clean_res:?}");

    let _ = std::fs::remove_dir_all(&tmp);
}
