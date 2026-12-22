use memorycastle::code::{self, OutcomeKind};
use memorycastle::db;
use memorycastle::discovery;
use memorycastle::embed::{self, HashEmbedder};
use memorycastle::store;

fn setup_proj(name: &str) -> (rusqlite::Connection, i64) {
    let conn = db::open_memory().unwrap();
    conn.execute(
        "INSERT INTO projects(name, paths, added_at) VALUES (?1, '[]', 1)",
        [name],
    )
    .unwrap();
    let pid = conn.last_insert_rowid();
    (conn, pid)
}

#[test]
fn p0_delivery_routing_beats_storage_mutators_config_and_fetch_helpers() {
    let tmp = std::env::temp_dir().join(format!("mc_1026_routing_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("crates/server/src/storage")).unwrap();
    std::fs::create_dir_all(tmp.join("crates/message-store/src")).unwrap();
    std::fs::create_dir_all(tmp.join("crates/mobile-core/src")).unwrap();

    std::fs::write(
        tmp.join("crates/server/src/l3_supervisor.rs"),
        r#"
pub fn complete_ordered(item: Row, router: &Router) {
    let _ = item.route_push(router, 1);
}
pub fn route_push(&self, router: &Router, now_ms: u64) -> bool {
    let event = OutboundEvent::Push(now_ms);
    let ok = router.send_to(&self.recipient_id, event.clone());
    router.send_to_except(&self.sender_id, self.sender_session_id, event);
    ok
}
pub fn run_post_commit_fanout_worker(batch: Batch, router: &Router) {
    if batch.items.iter().any(|outcome| outcome.durable) {
        for outcome in batch.items {
            if !outcome.durable {
                continue;
            }
            if outcome.inbox_sequence != 0 {
                let _ = outcome.item.route_push(router, 2);
            }
        }
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        tmp.join("crates/server/src/storage/hot_state.rs"),
        r#"
impl HotStateStore {
    pub fn set_route(&mut self, key: u64, val: u64) {
        self.routes.insert(key, val);
    }
    pub fn remove_route_if_matches(&mut self, key: u64, val: u64) {
        if self.routes.get(&key) == Some(&val) { self.routes.remove(&key); }
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        tmp.join("crates/message-store/src/group_commit.rs"),
        r#"
impl GroupCommitConfig {
    pub fn batch_max_items(&self) -> usize {
        self.max_items
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        tmp.join("crates/mobile-core/src/sync_receive.rs"),
        r#"
impl SyncCoordinator {
    pub fn fail_durable_fetch(&mut self, recipient_id: u64) {
        self.failed_online.push(recipient_id);
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        tmp.join("crates/mobile-core/src/ams_lite_backend.rs"),
        r#"
impl ExperimentalAmsLiteBackend {
    pub fn persist_message_accepted(&mut self, sender_id: u64) {
        self.accepted.push(sender_id);
    }
}
"#,
    )
    .unwrap();

    let (mut conn, pid) = setup_proj("RoutingDemo");
    code::index(&mut conn, pid, &tmp).unwrap();

    assert!(!code::has_outbound_routing_evidence(&conn, pid, "crates/server/src/storage/hot_state.rs", "set_route"));
    assert!(code::has_outbound_routing_evidence(&conn, pid, "crates/server/src/l3_supervisor.rs", "run_post_commit_fanout_worker"));

    let r_fail = code::explore(&conn, pid, "Where does the server route messages if persistence fails?", 4).unwrap();
    assert_eq!(r_fail.nodes[0].name, "run_post_commit_fanout_worker", "{r_fail:?}");

    let r_batch = code::explore(&conn, pid, "Which messages are sent when only some items in a batch are durable?", 4).unwrap();
    assert_eq!(r_batch.nodes[0].name, "run_post_commit_fanout_worker", "{r_batch:?}");

    let r_online = code::explore(&conn, pid, "Which code sends messages to online recipients after a failed commit?", 4).unwrap();
    assert!(
        r_online.nodes[0].name == "run_post_commit_fanout_worker" || r_online.nodes[0].name == "route_push",
        "unexpected top node: {r_online:?}"
    );

    let r_accept = code::explore(&conn, pid, "Which code sends MessageAccepted to the sender after commit?", 4).unwrap();
    assert!(
        r_accept.nodes[0].name == "run_post_commit_fanout_worker" || r_accept.nodes[0].name == "route_push",
        "unexpected top node: {r_accept:?}"
    );

    // Guard report on `run_post_commit_fanout_worker` notes unguarded sibling caller `complete_ordered`.
    let gr = code::analyze_outbound_guards_for_query(
        &conn,
        pid,
        Some(&tmp),
        "crates/server/src/l3_supervisor.rs",
        "run_post_commit_fanout_worker",
        OutcomeKind::Failure,
        "Where are messages dispatched after a database rollback?",
    )
    .unwrap();
    assert!(gr.summary.contains("!outcome.durable"), "{}", gr.summary);
    assert!(gr.summary.contains("complete_ordered"), "{}", gr.summary);
    assert!(gr.summary.contains("conditions not transferred"), "{}", gr.summary);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn p0_missing_hard_platform_anchor_abstains_even_with_generic_overlap() {
    let tmp = std::env::temp_dir().join(format!("mc_1026_wasm_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src/engine")).unwrap();
    std::fs::write(
        tmp.join("src/engine/doc.rs"),
        r#"
pub fn compile_tex_document(src: &str) -> Vec<u8> {
    src.as_bytes().to_vec()
}
pub fn tex_tokens(src: &str) -> usize {
    src.len()
}
"#,
    )
    .unwrap();

    let (mut conn, pid) = setup_proj("DocEngine");
    code::index(&mut conn, pid, &tmp).unwrap();

    let r = code::explore_with_options(
        &conn,
        pid,
        "How does DocEngine compile a TeX document in the browser with WebAssembly?",
        4,
        true,
    )
    .unwrap();
    assert!(r.abstained, "expected abstention for missing wasm anchor, got {r:?}");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn p0_slash_delimited_composite_session_count_rejects_unrelated_stage() {
    let tmp = std::env::temp_dir().join(format!("mc_1026_meas_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("bench/scale")).unwrap();
    std::fs::write(
        tmp.join("bench/scale/README.md"),
        r#"
# Scale Benchmarks
stage=40,000, duration=5s
acceptance p99: 160 ms
"#,
    )
    .unwrap();

    let obs = store::find_bench_observation(&tmp, "What is the p99 latency for 500/3/487/9 sessions?");
    assert!(obs.is_none(), "expected None for unmatched composite count, got {obs:?}");
    let conds = store::measurement_query_conditions("What is the p99 latency for 500/3/487/9 sessions?");
    assert!(conds.contains("breakdown=500/3/487/9"), "{conds}");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn p1_verify_skips_sibling_test_via_shared_fixture_loader() {
    let tmp = std::env::temp_dir().join(format!("mc_1026_verify_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("crates/pq/tests")).unwrap();
    std::fs::write(
        tmp.join("crates/pq/tests/acvp_mlkem.rs"),
        r#"
fn cases() -> Vec<u32> { vec![1, 2] }

#[test]
fn acvp_encapsulation() {
    assert!(!cases().is_empty());
}

#[test]
fn acvp_encapsulation_key_check() {
    assert!(!cases().is_empty());
}
"#,
    )
    .unwrap();

    let (mut conn, pid) = setup_proj("PqSib");
    code::index(&mut conn, pid, &tmp).unwrap();

    let vp = code::verify_tests_for(
        &conn,
        pid,
        Some(&tmp),
        "acvp_encapsulation",
        "crates/pq/tests/acvp_mlkem.rs",
        "Which ACVP test covers ML-KEM-1024 encapsulation?",
        2,
    )
    .unwrap();
    assert!(
        vp.tests.is_empty(),
        "sibling test should not leak via shared fixture loader: {:?}",
        vp.tests
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn p1_negated_verb_cli_harness_type_def_and_predicate_direction() {
    let tmp = std::env::temp_dir().join(format!("mc_1026_rank_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src")).unwrap();
    std::fs::create_dir_all(tmp.join("testing/src")).unwrap();
    std::fs::create_dir_all(tmp.join("crates/data/src")).unwrap();

    std::fs::write(
        tmp.join("src/main.rs"),
        r#"
pub fn print_help() {
    println!("usage: direct lowering oracle engine");
}
pub fn build(guarded: bool, direct_lowering: bool, oracle_engine: bool) -> bool {
    guarded && direct_lowering && oracle_engine
}
"#,
    )
    .unwrap();
    std::fs::write(
        tmp.join("testing/src/main.rs"),
        r#"
pub fn guarded() -> bool { true }
"#,
    )
    .unwrap();
    std::fs::write(
        tmp.join("crates/data/src/preview.rs"),
        r#"
impl BlobWriter {
    pub fn u32s(&mut self, v: u32) { self.write_pdf(v); }
}
pub fn run_with_preview(doc: &str) -> usize { doc.len() }
pub fn write_pdf(doc: &str) -> usize { doc.len() }
pub struct CallMuteState {
    pub muted: bool,
}
impl CallStore {
    pub fn toggle_mute(&mut self) {}
}
pub fn is_transfer_in_progress(id: u64) -> bool { id > 0 }
pub fn mark_transfer_in_progress(id: u64) { let _ = id; }
"#,
    )
    .unwrap();

    let (mut conn, pid) = setup_proj("RankDemo");
    code::index(&mut conn, pid, &tmp).unwrap();

    let r_cli = code::explore(&conn, pid, "Where does the CLI select between guarded direct lowering and the oracle engine?", 4).unwrap();
    assert_eq!(r_cli.nodes[0].path, "src/main.rs", "{r_cli:?}");
    assert_eq!(r_cli.nodes[0].name, "build", "{r_cli:?}");

    let r_prev = code::explore(&conn, pid, "How do I preview a document without writing a PDF?", 4).unwrap();
    assert_eq!(r_prev.nodes[0].name, "run_with_preview", "{r_prev:?}");

    let r_type = code::explore(&conn, pid, "Where is CallMuteState defined?", 4).unwrap();
    assert_eq!(r_type.nodes[0].name, "CallMuteState", "{r_type:?}");

    let r_pred = code::explore(&conn, pid, "is_transfer_in_progress predicate check", 4).unwrap();
    assert_eq!(r_pred.nodes[0].name, "is_transfer_in_progress", "{r_pred:?}");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn p1_embed_code_defs_populates_vectors_prunes_orphans_and_scores() {
    let tmp = std::env::temp_dir().join(format!("mc_1026_vec_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src")).unwrap();
    std::fs::write(
        tmp.join("src/auth.rs"),
        r#"
pub fn rotate_signing_key(epoch: u64) -> u64 { epoch + 1 }
pub fn render_banner(title: &str) -> String { title.to_string() }
"#,
    )
    .unwrap();

    let (mut conn, pid) = setup_proj("VecDemo");
    code::index(&mut conn, pid, &tmp).unwrap();

    let sdef = HashEmbedder::space_def(64);
    let space = embed::ensure_space(&conn, &sdef).unwrap();
    let mut emb = HashEmbedder { dims: 64 };

    let n = discovery::embed_code_defs(&mut conn, pid, &space, &mut emb, Some(10)).unwrap();
    assert_eq!(n, 2);
    assert!(discovery::has_code_vectors(&conn, pid, space.id));

    // Re-running is idempotent.
    let n2 = discovery::embed_code_defs(&mut conn, pid, &space, &mut emb, Some(10)).unwrap();
    assert_eq!(n2, 0);

    let mut qv = Vec::new();
    embed::Embedder::embed(&mut emb, &["rotate signing key"], &mut qv).unwrap();
    let ranked = discovery::code_vector_scores(&conn, pid, space.id, &qv, None).unwrap();
    assert_eq!(ranked.len(), 2);

    // Deleting a file and running embed_code_defs prunes orphaned vectors.
    std::fs::remove_file(tmp.join("src/auth.rs")).unwrap();
    code::index(&mut conn, pid, &tmp).unwrap();
    let _ = discovery::embed_code_defs(&mut conn, pid, &space, &mut emb, Some(10)).unwrap();
    assert!(!discovery::has_code_vectors(&conn, pid, space.id));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn p2_python_and_go_generalization() {
    let tmp = std::env::temp_dir().join(format!("mc_1026_poly_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("py_svc")).unwrap();
    std::fs::create_dir_all(tmp.join("go_svc")).unwrap();

    std::fs::write(
        tmp.join("py_svc/invoice.py"),
        r#"
def calculate_tax(subtotal: float, rate: float) -> float:
    return subtotal * rate

def finalize_invoice(subtotal: float, rate: float) -> float:
    return subtotal + calculate_tax(subtotal, rate)
"#,
    )
    .unwrap();
    std::fs::write(
        tmp.join("py_svc/test_invoice.py"),
        r#"
def test_calculate_tax():
    assert calculate_tax(100.0, 0.2) == 20.0
"#,
    )
    .unwrap();
    std::fs::write(
        tmp.join("go_svc/scheduler.go"),
        r#"
package scheduler

func RetryDelay(attempt int) int {
    return attempt * 10
}

func ScheduleJob(attempt int) int {
    return RetryDelay(attempt)
}
"#,
    )
    .unwrap();
    std::fs::write(
        tmp.join("go_svc/scheduler_test.go"),
        r#"
package scheduler

func TestRetryDelay() {
    _ = RetryDelay(2)
}
"#,
    )
    .unwrap();

    let (mut conn, pid) = setup_proj("PolyDemo");
    code::index(&mut conn, pid, &tmp).unwrap();

    let r_py = code::explore(&conn, pid, "Where is invoice tax calculated?", 4).unwrap();
    assert_eq!(r_py.nodes[0].name, "calculate_tax", "{r_py:?}");

    let r_go = code::explore(&conn, pid, "Where is job retry delay computed?", 4).unwrap();
    assert!(
        r_go.nodes.iter().take(2).any(|n| n.name == "RetryDelay"),
        "expected RetryDelay in top 2: {r_go:?}"
    );
    assert!(r_go.tests.iter().any(|t| t.contains("TestRetryDelay")), "{r_go:?}");

    let _ = std::fs::remove_dir_all(&tmp);
}
