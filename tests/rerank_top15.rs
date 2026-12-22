use memorycastle::rerank::{rerank_top_k, CrossEncoder, MicroInteractionReranker, RERANK_TOP_K};
use memorycastle::search::{Hit, Trace};
use memorycastle::Result;

fn make_hit(id: i64, heading: &str, text: &str, score: f32) -> Hit {
    Hit {
        chunk_id: id,
        note_id: id,
        project_id: 1,
        project: "p".into(),
        path: format!("memorycastle/journal/{id}.md"),
        heading: heading.into(),
        saved_at: 100,
        dated: None,
        source: "journal".into(),
        superseded_by: None,
        files: vec![],
        text: text.into(),
        line: 1,
        end: 10,
        trace: Trace { score, confidence: 0.7, ..Default::default() },
        code_changed: vec![],
        draft_modified: false,
        parts: vec![],
    }
}

struct MockCE(Vec<f32>);
impl CrossEncoder for MockCE {
    fn score_pairs(&mut self, _query: &str, docs: &[(&str, &str)]) -> Result<Vec<f32>> {
        Ok(self.0.iter().copied().take(docs.len()).collect())
    }
}

#[test]
fn rerank_only_touches_top_15_and_promotes_best_pair() {
    let mut hits: Vec<Hit> = (0..20)
        .map(|i| make_hit(i, "h", "unrelated filler text", 10.0 - i as f32 * 0.1))
        .collect();
    // Put a slightly lower-scored candidate at #4 with the exact ordered bigram.
    hits[4].text = "duplicate delivery after restart window".into();
    // Put a candidate at #18 (OUTSIDE top 15) — must never move!
    hits[18].text = "duplicate delivery after restart window".into();

    let mut ce = MicroInteractionReranker;
    let touched = rerank_top_k("duplicate delivery restart", &mut hits, &mut ce, 100).unwrap();
    assert_eq!(touched, RERANK_TOP_K, "must cap cross-encoder calls strictly at 15");
    assert_eq!(hits[0].chunk_id, 4, "exact bigram match inside top 15 should be promoted to #1");
    assert_eq!(hits[18].chunk_id, 18, "candidate outside top 15 must remain untouched");
}

#[test]
fn rerank_never_alters_confidence_or_abstention_gate() {
    let mut hits = vec![
        make_hit(1, "a", "alpha beta", 5.0),
        make_hit(2, "b", "gamma delta", 4.9),
    ];
    let c0 = hits[0].trace.confidence;
    let c1 = hits[1].trace.confidence;
    let mut mock = MockCE(vec![0.1, 0.99]);
    rerank_top_k("gamma", &mut hits, &mut mock, 15).unwrap();
    assert_eq!(hits[0].chunk_id, 2);
    assert_eq!(hits[0].trace.confidence, c1);
    assert_eq!(hits[1].trace.confidence, c0);
}
