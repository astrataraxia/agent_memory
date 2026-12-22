mod common;

use agent_memory::domain::{SearchQuery, SortOrder};
use common::{assistant_line, tool_result_line, user_line, FixtureEnv};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Deserialize)]
struct EvalCorpus {
    sessions: Vec<CorpusSession>,
    cases: Vec<EvalCase>,
}

#[derive(Debug, Deserialize)]
struct CorpusSession {
    session_id: String,
    events: Vec<CorpusEvent>,
}

#[derive(Debug, Deserialize)]
struct CorpusEvent {
    step_index: i64,
    timestamp: String,
    #[serde(rename = "type")]
    kind: String,
    content: String,
    #[serde(default)]
    tool_calls: Vec<Value>,
}

#[derive(Debug, Deserialize)]
struct EvalCase {
    name: String,
    category: String,
    query: String,
    boost_project: Option<String>,
    expected_session: String,
    expected_substring: String,
    #[serde(default)]
    expected_role: Option<String>,
}

#[derive(Default)]
struct CategoryAcc {
    total: usize,
    hit_at_1: usize,
    mrr_sum: f64,
}

#[test]
fn search_quality_eval_harness_recall_and_mrr() {
    let corpus: EvalCorpus = serde_json::from_str(include_str!("fixtures/eval_corpus.json"))
        .expect("valid tests/fixtures/eval_corpus.json");

    let env = FixtureEnv::new();
    for sess in &corpus.sessions {
        let lines: Vec<String> = sess
            .events
            .iter()
            .map(|ev| match ev.kind.as_str() {
                "user" => user_line(ev.step_index, &ev.timestamp, &ev.content),
                "assistant" => assistant_line(
                    ev.step_index,
                    &ev.timestamp,
                    Some(&ev.content),
                    None,
                    ev.tool_calls.clone(),
                ),
                "tool_result" => tool_result_line(ev.step_index, &ev.timestamp, &ev.content),
                other => panic!("unsupported corpus event type '{}'", other),
            })
            .collect();
        env.write_session_lines(&sess.session_id, &lines);
    }

    let mut storage = env.open_storage();
    let rep = env.sync_all(&mut storage);
    assert_eq!(rep.files_synced, corpus.sessions.len());

    let total = corpus.cases.len() as f64;
    let mut hit_at_1 = 0usize;
    let mut hit_at_3 = 0usize;
    let mut hit_at_5 = 0usize;
    let mut mrr_sum = 0.0f64;
    let mut by_category: BTreeMap<String, CategoryAcc> = BTreeMap::new();

    for case in &corpus.cases {
        let hits = storage
            .search(&SearchQuery {
                query: case.query.clone(),
                boost_project: case.boost_project.clone(),
                max_per_session: Some(2),
                sort: SortOrder::Relevance,
                limit: 5,
                ..Default::default()
            })
            .unwrap();

        let sub_lower = case.expected_substring.to_ascii_lowercase();
        let rank = hits
            .iter()
            .position(|h| {
                h.session_id == case.expected_session
                    && h.snippet.to_ascii_lowercase().contains(&sub_lower)
                    && case
                        .expected_role
                        .as_deref()
                        .is_none_or(|r| h.role.as_str() == r)
            })
            .or_else(|| {
                hits.iter().position(|h| {
                    h.session_id == case.expected_session
                        && h.snippet.to_ascii_lowercase().contains(&sub_lower)
                })
            })
            .or_else(|| {
                hits.iter()
                    .position(|h| h.session_id == case.expected_session)
            });

        let cat = by_category.entry(case.category.clone()).or_default();
        cat.total += 1;

        match rank {
            Some(0) => {
                hit_at_1 += 1;
                hit_at_3 += 1;
                hit_at_5 += 1;
                mrr_sum += 1.0;
                cat.hit_at_1 += 1;
                cat.mrr_sum += 1.0;
            }
            Some(r) if r < 3 => {
                hit_at_3 += 1;
                hit_at_5 += 1;
                let rr = 1.0 / (r as f64 + 1.0);
                mrr_sum += rr;
                cat.mrr_sum += rr;
            }
            Some(r) if r < 5 => {
                hit_at_5 += 1;
                let rr = 1.0 / (r as f64 + 1.0);
                mrr_sum += rr;
                cat.mrr_sum += rr;
            }
            _ => {
                panic!(
                    "eval case '{}' ({}) missed completely; got sessions: {:?}",
                    case.name,
                    case.category,
                    hits.iter().map(|h| &h.session_id).collect::<Vec<_>>()
                );
            }
        }
    }

    let recall_at_1 = hit_at_1 as f64 / total;
    let recall_at_3 = hit_at_3 as f64 / total;
    let recall_at_5 = hit_at_5 as f64 / total;
    let mrr = mrr_sum / total;

    eprintln!(
        "[eval_search] cases={} | Recall@1={:.3} | Recall@3={:.3} | Recall@5={:.3} | MRR={:.3}",
        corpus.cases.len(),
        recall_at_1,
        recall_at_3,
        recall_at_5,
        mrr
    );
    for (name, acc) in &by_category {
        eprintln!(
            "  - {:24} cases={:<2} | Recall@1={:.3} | MRR={:.3}",
            name,
            acc.total,
            acc.hit_at_1 as f64 / acc.total as f64,
            acc.mrr_sum / acc.total as f64
        );
    }

    assert!(
        recall_at_1 >= 0.65,
        "Recall@1 regressed: {:.3} < 0.65",
        recall_at_1
    );
    assert!(
        recall_at_3 >= 0.90,
        "Recall@3 regressed: {:.3} < 0.90",
        recall_at_3
    );
    assert!(
        recall_at_5 >= 0.95,
        "Recall@5 regressed: {:.3} < 0.95",
        recall_at_5
    );
    assert!(mrr >= 0.80, "MRR regressed: {:.3} < 0.80", mrr);
}
