use crate::decision::CurationPrediction;
use crate::domain::CurationKind;
use crate::storage::Storage;
use anyhow::Result;
use rusqlite::params;
use std::collections::BTreeMap;

impl Storage {
    /// Returns up to `limit` most recent events that have not yet been classified in `event_curation`.
    /// When `messages_only` is true (default), restricts to conversation messages (`event_type = 'message'`).
    pub fn list_uncurated_events(
        &self,
        limit: usize,
        messages_only: bool,
    ) -> Result<Vec<(i64, String, String, String)>> {
        let sql = if messages_only {
            "SELECT e.id, e.role, e.event_type, e.content
             FROM events e
             LEFT JOIN event_curation ec ON ec.event_id = e.id
             WHERE ec.event_id IS NULL
               AND e.event_type = 'message'
               AND LENGTH(TRIM(e.content)) >= 4
             ORDER BY e.id DESC
             LIMIT ?1"
        } else {
            "SELECT e.id, e.role, e.event_type, e.content
             FROM events e
             LEFT JOIN event_curation ec ON ec.event_id = e.id
             WHERE ec.event_id IS NULL
               AND LENGTH(TRIM(e.content)) >= 4
             ORDER BY e.id DESC
             LIMIT ?1"
        };
        let mut stmt = self.conn().prepare(sql)?;
        let rows = stmt
            .query_map([limit as i64], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn upsert_event_curation(
        &self,
        event_id: i64,
        pred: &CurationPrediction,
        model_name: &str,
    ) -> Result<()> {
        self.conn().execute(
            "INSERT INTO event_curation (
                event_id, kind, confidence, worth_saving_prob, model_name, classified_at
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             )
             ON CONFLICT(event_id) DO UPDATE SET
                kind = excluded.kind,
                confidence = excluded.confidence,
                worth_saving_prob = excluded.worth_saving_prob,
                model_name = excluded.model_name,
                classified_at = excluded.classified_at",
            params![
                event_id,
                pred.kind.as_str(),
                pred.confidence as f64,
                pred.worth_saving_prob as f64,
                model_name
            ],
        )?;
        Ok(())
    }

    pub fn curation_counts(&self) -> Result<BTreeMap<CurationKind, i64>> {
        let mut stmt = self
            .conn()
            .prepare("SELECT kind, COUNT(*) FROM event_curation GROUP BY kind ORDER BY kind ASC")?;
        let mut counts = BTreeMap::new();
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let kind_str: String = row.get(0)?;
            let count: i64 = row.get(1)?;
            if let Ok(kind) = kind_str.parse::<CurationKind>() {
                counts.insert(kind, count);
            }
        }
        Ok(counts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{EventInput, EventType, Role, SearchQuery, SessionKind, SessionRecord};

    #[test]
    fn curation_boosts_decisions_and_downweights_noise_in_search() {
        let mut storage = Storage::open_in_memory().unwrap();
        let session = SessionRecord {
            session_id: "sess-curate".into(),
            source_agent: "antigravity".into(),
            session_kind: Some(SessionKind::User),
            parent_session_id: None,
            project_path: None,
            title: Some("Curation boost test".into()),
            started_at: "2026-12-10T00:00:00Z".into(),
            updated_at: "2026-12-10T00:01:00Z".into(),
        };
        let events = [
            EventInput {
                session_id: "sess-curate".into(),
                external_id: "cur-1".into(),
                seq: 0,
                timestamp: "2026-12-10T00:01:00Z".into(),
                role: Role::Assistant,
                event_type: EventType::Message,
                tool_name: None,
                content: "CURATION_TARGET_KEY log line".into(),
                content_size: 28,
                truncated: false,
                source_file: None,
                source_line: None,
                source_byte_offset: None,
                metadata_json: None,
            },
            EventInput {
                session_id: "sess-curate".into(),
                external_id: "cur-2".into(),
                seq: 1,
                timestamp: "2026-12-10T00:00:00Z".into(),
                role: Role::Assistant,
                event_type: EventType::Message,
                tool_name: None,
                content: "CURATION_TARGET_KEY log line".into(),
                content_size: 28,
                truncated: false,
                source_file: None,
                source_line: None,
                source_byte_offset: None,
                metadata_json: None,
            },
        ];
        storage.write_batch(Some(&session), &events, None).unwrap();

        let uncurated = storage.list_uncurated_events(10, true).unwrap();
        assert_eq!(uncurated.len(), 2);

        let newer_id = uncurated[0].0; // seq 1 or seq 0; mark id 1 as noise and id 2 as decision
        let older_id = uncurated[1].0;

        storage
            .upsert_event_curation(
                newer_id,
                &CurationPrediction {
                    kind: CurationKind::Noise,
                    confidence: 0.95,
                    worth_saving_prob: 0.05,
                    worth_saving: false,
                    probs: BTreeMap::new(),
                },
                "test",
            )
            .unwrap();
        storage
            .upsert_event_curation(
                older_id,
                &CurationPrediction {
                    kind: CurationKind::Decision,
                    confidence: 0.92,
                    worth_saving_prob: 0.92,
                    worth_saving: true,
                    probs: BTreeMap::new(),
                },
                "test",
            )
            .unwrap();

        let hits = storage
            .search(&SearchQuery {
                query: "CURATION_TARGET_KEY".into(),
                limit: 5,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(
            hits[0].event_id, older_id,
            "decision event should outrank noise event"
        );
        assert!(hits[0].score > hits[1].score);

        let counts = storage.curation_counts().unwrap();
        assert_eq!(counts.get(&CurationKind::Decision), Some(&1));
        assert_eq!(counts.get(&CurationKind::Noise), Some(&1));

        let curated_hits = storage
            .search(&SearchQuery {
                query: "CURATION_TARGET_KEY".into(),
                curated_only: true,
                limit: 5,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(curated_hits.len(), 1);
        assert_eq!(curated_hits[0].event_id, older_id);

        let kind_hits = storage
            .search(&SearchQuery {
                query: "CURATION_TARGET_KEY".into(),
                curation_kind: Some(CurationKind::Noise),
                limit: 5,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(kind_hits.len(), 1);
        assert_eq!(kind_hits[0].event_id, newer_id);
    }

    #[test]
    fn list_uncurated_filters_short_content_respects_messages_only_and_upsert_overwrites() {
        let mut storage = Storage::open_in_memory().unwrap();
        let session = SessionRecord {
            session_id: "sess-curate-edge".into(),
            source_agent: "antigravity".into(),
            session_kind: Some(SessionKind::User),
            parent_session_id: None,
            project_path: None,
            title: Some("Edge filter test".into()),
            started_at: "2026-12-10T00:00:00Z".into(),
            updated_at: "2026-12-10T00:05:00Z".into(),
        };
        let mk = |seq: i64, ext: &str, ev_type: EventType, content: &str| EventInput {
            session_id: "sess-curate-edge".into(),
            external_id: ext.into(),
            seq,
            timestamp: format!("2026-12-10T00:0{}:00Z", seq),
            role: Role::Assistant,
            event_type: ev_type,
            tool_name: None,
            content: content.into(),
            content_size: content.len() as i64,
            truncated: false,
            source_file: None,
            source_line: None,
            source_byte_offset: None,
            metadata_json: None,
        };
        let events = [
            mk(0, "short-ws", EventType::Message, "   "),
            mk(1, "short-3", EventType::Message, "ok!"),
            mk(2, "valid-msg", EventType::Message, "Valid message content"),
            mk(3, "tool-res", EventType::ToolResult, "Tool output payload"),
            mk(4, "tool-call", EventType::ToolCall, "run_command ls -la"),
        ];
        storage.write_batch(Some(&session), &events, None).unwrap();

        // limit = 0 -> empty
        assert!(storage.list_uncurated_events(0, true).unwrap().is_empty());

        // messages_only = true -> excludes whitespace, <4 char msg, tool_call, tool_result
        let msg_only = storage.list_uncurated_events(10, true).unwrap();
        assert_eq!(msg_only.len(), 1);
        assert_eq!(msg_only[0].2, "message");
        assert_eq!(msg_only[0].3, "Valid message content");

        // messages_only = false -> includes tool_call and tool_result, still skips <4 char
        let all = storage.list_uncurated_events(10, false).unwrap();
        assert_eq!(all.len(), 3);

        // Classify valid-msg as noise, then re-classify (upsert) as resolution
        let valid_id = msg_only[0].0;
        let pred_noise = CurationPrediction {
            kind: CurationKind::Noise,
            confidence: 0.8,
            worth_saving_prob: 0.2,
            worth_saving: false,
            probs: BTreeMap::new(),
        };
        storage
            .upsert_event_curation(valid_id, &pred_noise, "m-v1")
            .unwrap();
        assert!(storage.list_uncurated_events(10, true).unwrap().is_empty());
        assert_eq!(
            storage.curation_counts().unwrap().get(&CurationKind::Noise),
            Some(&1)
        );

        let pred_res = CurationPrediction {
            kind: CurationKind::Resolution,
            confidence: 0.96,
            worth_saving_prob: 0.96,
            worth_saving: true,
            probs: BTreeMap::new(),
        };
        storage
            .upsert_event_curation(valid_id, &pred_res, "m-v2")
            .unwrap();
        let counts = storage.curation_counts().unwrap();
        assert_eq!(counts.get(&CurationKind::Noise), None);
        assert_eq!(counts.get(&CurationKind::Resolution), Some(&1));
    }

    #[test]
    fn curation_three_tier_ranking_and_empty_query_recent_filters() {
        let mut storage = Storage::open_in_memory().unwrap();
        let session = SessionRecord {
            session_id: "sess-3tier".into(),
            source_agent: "antigravity".into(),
            session_kind: Some(SessionKind::User),
            parent_session_id: None,
            project_path: None,
            title: Some("Three tier ranking".into()),
            started_at: "2026-12-10T00:00:00Z".into(),
            updated_at: "2026-12-10T00:03:00Z".into(),
        };
        // Give identical content & timestamp so only curation multiplier separates scores
        let mk = |seq: i64, ext: &str| EventInput {
            session_id: "sess-3tier".into(),
            external_id: ext.into(),
            seq,
            timestamp: "2026-12-10T00:00:00Z".into(),
            role: Role::Assistant,
            event_type: EventType::Message,
            tool_name: None,
            content: "THREE_TIER_TOKEN identical text".into(),
            content_size: 31,
            truncated: false,
            source_file: None,
            source_line: None,
            source_byte_offset: None,
            metadata_json: None,
        };
        storage
            .write_batch(
                Some(&session),
                &[mk(0, "t-noise"), mk(1, "t-unclassified"), mk(2, "t-pref")],
                None,
            )
            .unwrap();

        let rows = storage.list_uncurated_events(10, true).unwrap();
        // ORDER BY id DESC -> rows[0] is seq=2 (t-pref), rows[1] is seq=1 (unclassified), rows[2] is seq=0 (noise)
        let pref_id = rows[0].0;
        let unclass_id = rows[1].0;
        let noise_id = rows[2].0;

        storage
            .upsert_event_curation(
                pref_id,
                &CurationPrediction {
                    kind: CurationKind::Preference,
                    confidence: 0.91,
                    worth_saving_prob: 0.91,
                    worth_saving: true,
                    probs: BTreeMap::new(),
                },
                "test",
            )
            .unwrap();
        storage
            .upsert_event_curation(
                noise_id,
                &CurationPrediction {
                    kind: CurationKind::Noise,
                    confidence: 0.99,
                    worth_saving_prob: 0.01,
                    worth_saving: false,
                    probs: BTreeMap::new(),
                },
                "test",
            )
            .unwrap();

        // FTS relevance ranking: preference (1.25x) > unclassified (1.0x) > noise (0.65x)
        let hits = storage
            .search(&SearchQuery {
                query: "THREE_TIER_TOKEN".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].event_id, pref_id);
        assert_eq!(hits[1].event_id, unclass_id);
        assert_eq!(hits[2].event_id, noise_id);
        assert!(hits[0].score > hits[1].score);
        assert!(hits[1].score > hits[2].score);

        // Non-FTS empty query path must also honor curated_only & curation_kind
        let recent_curated = storage
            .search(&SearchQuery {
                query: String::new(),
                curated_only: true,
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(recent_curated.len(), 1);
        assert_eq!(recent_curated[0].event_id, pref_id);

        let recent_noise = storage
            .search(&SearchQuery {
                query: String::new(),
                curation_kind: Some(CurationKind::Noise),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(recent_noise.len(), 1);
        assert_eq!(recent_noise[0].event_id, noise_id);

        // Contradictory filter: curated_only=true AND curation_kind=Noise -> 0 hits
        let impossible = storage
            .search(&SearchQuery {
                query: "THREE_TIER_TOKEN".into(),
                curated_only: true,
                curation_kind: Some(CurationKind::Noise),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert!(impossible.is_empty());
    }
}
