use crate::config::Config;
use crate::domain::{
    BatchDetailItem, EventDetailResult, ListSessionsQuery, SearchQuery, SearchResult,
    SessionContextResult, SessionSummary, SqlQueryOptions, SqlQueryResult, SyncReport,
};
use crate::ingest;
use crate::storage::query::build_event_detail;
use crate::storage::Storage;
use anyhow::Result;
use std::time::{Duration, Instant};

const MIN_BATCH_DETAIL_BUDGET: usize = 1_000;
const MAX_BATCH_DETAIL_BUDGET: usize = 64_000;
const MIN_BATCH_PER_ITEM_CHARS: usize = 500;

#[derive(Debug, Clone, Copy)]
pub struct ContextRequest {
    pub event_id: i64,
    pub before: usize,
    pub after: usize,
    pub max_chars: usize,
}

#[derive(Debug, Clone, Copy)]
pub struct DetailRequest {
    pub event_id: i64,
    pub offset: usize,
    pub limit: usize,
    pub full: bool,
}

pub fn merge_session_filters(single: Option<String>, list: Vec<String>) -> Option<Vec<String>> {
    match (single, list.is_empty()) {
        (Some(s), true) => Some(vec![s]),
        (Some(s), false) => Some(list.into_iter().filter(|id| id == &s).collect()),
        (None, false) => Some(list),
        (None, true) => None,
    }
}

pub struct MemoryService<'a> {
    storage: &'a mut Storage,
    cfg: &'a Config,
    caller: &'a str,
}

impl<'a> MemoryService<'a> {
    pub fn new(storage: &'a mut Storage, cfg: &'a Config, caller: &'a str) -> Self {
        Self {
            storage,
            cfg,
            caller,
        }
    }

    pub fn lazy_sync(&mut self) -> Result<Option<SyncReport>> {
        let Some(_lock) = ingest::try_acquire_sync_lock(&self.cfg.db_path)? else {
            return Ok(None);
        };
        let adapters = ingest::default_adapters(self.cfg);
        let budget = Duration::from_millis(self.cfg.lazy_sync_budget_ms);
        let report = ingest::sync_all(self.storage, &adapters, self.cfg, Some(budget))?;
        Ok(Some(report))
    }

    pub fn search(&self, tool_name: &str, query: &SearchQuery) -> Result<SearchResult> {
        let t0 = Instant::now();
        let res = self.storage.search_with_meta(query)?;
        if self.cfg.usage_metrics {
            let elapsed_ms = t0.elapsed().as_millis() as u64;
            let _ = self.storage.record_search_usage(
                self.caller,
                tool_name,
                &query.query,
                &res,
                elapsed_ms,
            );
        }
        Ok(res)
    }

    pub fn session_context(
        &self,
        tool_name: &str,
        req: ContextRequest,
    ) -> Result<SessionContextResult> {
        let t0 = Instant::now();
        let ctx =
            self.storage
                .get_session_context(req.event_id, req.before, req.after, req.max_chars)?;
        if self.cfg.usage_metrics {
            let elapsed_ms = t0.elapsed().as_millis() as u64;
            let _ = self.storage.record_followup_usage(
                self.caller,
                tool_name,
                &[req.event_id],
                ctx.events.len(),
                elapsed_ms,
            );
        }
        Ok(ctx)
    }

    fn load_source_content(
        &self,
        file: &str,
        byte_offset: Option<i64>,
        line: Option<i64>,
    ) -> Option<String> {
        ingest::read_raw_content_from_source(file, byte_offset, line, self.cfg.redact_secrets)
    }

    pub fn event_detail(&self, tool_name: &str, req: DetailRequest) -> Result<EventDetailResult> {
        let t0 = Instant::now();
        let detail = self.storage.get_event_detail(
            req.event_id,
            req.offset,
            req.limit,
            req.full,
            |file, byte_offset, line| self.load_source_content(file, byte_offset, line),
        )?;
        if self.cfg.usage_metrics {
            let elapsed_ms = t0.elapsed().as_millis() as u64;
            let _ = self.storage.record_followup_usage(
                self.caller,
                tool_name,
                &[req.event_id],
                1,
                elapsed_ms,
            );
        }
        Ok(detail)
    }

    pub fn event_details_batch(
        &self,
        tool_name: &str,
        ids: &[i64],
        total_budget: usize,
        full: bool,
    ) -> Result<Vec<BatchDetailItem>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let t0 = Instant::now();
        let per_item_limit = (total_budget.clamp(MIN_BATCH_DETAIL_BUDGET, MAX_BATCH_DETAIL_BUDGET)
            / ids.len())
            .max(MIN_BATCH_PER_ITEM_CHARS);
        let rows = self.storage.get_events_by_ids(ids)?;
        let mut items = Vec::with_capacity(ids.len());
        let mut found_count = 0usize;

        for &id in ids {
            let Some(row) = rows.get(&id) else {
                items.push(BatchDetailItem::NotFound(id));
                continue;
            };
            let detail = build_event_detail(row, 0, per_item_limit, full, |f, off, ln| {
                self.load_source_content(f, off, ln)
            });
            found_count += 1;
            items.push(BatchDetailItem::Found(Box::new(detail)));
        }

        if self.cfg.usage_metrics {
            let elapsed_ms = t0.elapsed().as_millis() as u64;
            let _ = self.storage.record_followup_usage(
                self.caller,
                tool_name,
                ids,
                found_count,
                elapsed_ms,
            );
        }
        Ok(items)
    }

    pub fn list_sessions(
        &self,
        tool_name: &str,
        query: &ListSessionsQuery,
    ) -> Result<Vec<SessionSummary>> {
        let t0 = Instant::now();
        let sessions = self.storage.list_sessions(query)?;
        if self.cfg.usage_metrics {
            let elapsed_ms = t0.elapsed().as_millis() as u64;
            let _ =
                self.storage
                    .record_other_usage(self.caller, tool_name, sessions.len(), elapsed_ms);
        }
        Ok(sessions)
    }

    pub fn query_sql(
        &self,
        tool_name: &str,
        sql: &str,
        opts: &SqlQueryOptions,
    ) -> Result<SqlQueryResult> {
        let t0 = Instant::now();
        let result = self.storage.query_sql(sql, opts)?;
        if self.cfg.usage_metrics {
            let elapsed_ms = t0.elapsed().as_millis() as u64;
            let _ = self.storage.record_other_usage(
                self.caller,
                tool_name,
                result.row_count,
                elapsed_ms,
            );
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{EventInput, EventType, Role, SessionRecord};

    fn seed() -> Storage {
        let mut storage = Storage::open_in_memory().unwrap();
        let session = SessionRecord {
            session_id: "svc-s1".into(),
            source_agent: "antigravity".into(),
            session_kind: None,
            parent_session_id: None,
            project_path: None,
            title: Some("service test".into()),
            started_at: "2026-12-23T00:00:00Z".into(),
            updated_at: "2026-12-23T00:01:00Z".into(),
        };
        let events = vec![EventInput {
            session_id: "svc-s1".into(),
            external_id: "svc:0".into(),
            seq: 0,
            timestamp: "2026-12-23T00:00:00Z".into(),
            role: Role::Assistant,
            event_type: EventType::Message,
            tool_name: None,
            content: "facade smoke check".into(),
            content_size: 18,
            truncated: false,
            source_file: None,
            source_line: None,
            source_byte_offset: None,
            metadata_json: None,
        }];
        storage.write_batch(Some(&session), &events, None).unwrap();
        storage
    }

    #[test]
    fn merge_session_filters_handles_single_and_list() {
        assert_eq!(merge_session_filters(None, vec![]), None);
        assert_eq!(
            merge_session_filters(Some("a".into()), vec![]),
            Some(vec!["a".into()])
        );
        assert_eq!(
            merge_session_filters(None, vec!["a".into(), "b".into()]),
            Some(vec!["a".into(), "b".into()])
        );
        assert_eq!(
            merge_session_filters(Some("b".into()), vec!["a".into(), "b".into()]),
            Some(vec!["b".into()])
        );
        assert_eq!(
            merge_session_filters(Some("c".into()), vec!["a".into(), "b".into()]),
            Some(vec![])
        );
    }

    #[test]
    fn memory_service_runs_operations_and_respects_usage_flag() {
        let mut storage = seed();
        let cfg = Config {
            usage_metrics: true,
            ..Config::for_test(":memory:".into(), "/tmp".into())
        };
        let svc = MemoryService::new(&mut storage, &cfg, "cli");

        let found = svc
            .search(
                "search_memory",
                &SearchQuery {
                    query: "facade".into(),
                    limit: 5,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(found.hits.len(), 1);
        let id = found.hits[0].event_id;

        let ctx = svc
            .session_context(
                "get_session_context",
                ContextRequest {
                    event_id: id,
                    before: 1,
                    after: 1,
                    max_chars: 1000,
                },
            )
            .unwrap();
        assert_eq!(ctx.events.len(), 1);

        let detail = svc
            .event_detail(
                "get_event_detail",
                DetailRequest {
                    event_id: id,
                    offset: 0,
                    limit: 100,
                    full: false,
                },
            )
            .unwrap();
        assert!(detail.content.contains("facade"));

        let batch = svc
            .event_details_batch("get_event_detail", &[id, id, 9999], 4000, false)
            .unwrap();
        assert_eq!(batch.len(), 3);
        assert!(matches!(batch[0], BatchDetailItem::Found(_)));
        assert!(matches!(batch[1], BatchDetailItem::Found(_)));
        assert!(matches!(batch[2], BatchDetailItem::NotFound(9999)));

        let sessions = svc
            .list_sessions("list_recent_sessions", &ListSessionsQuery::default())
            .unwrap();
        assert_eq!(sessions.len(), 1);

        let sql = svc
            .query_sql(
                "query_sql",
                "SELECT COUNT(*) FROM events",
                &SqlQueryOptions::default(),
            )
            .unwrap();
        assert_eq!(sql.row_count, 1);

        let summary = storage.usage_summary("7d").unwrap();
        assert_eq!(summary.total_calls, 6);

        let cfg_off = Config {
            usage_metrics: false,
            ..Config::for_test(":memory:".into(), "/tmp".into())
        };
        let svc_off = MemoryService::new(&mut storage, &cfg_off, "cli");
        let _ = svc_off
            .list_sessions("list_recent_sessions", &ListSessionsQuery::default())
            .unwrap();
        assert_eq!(storage.usage_summary("7d").unwrap().total_calls, 6);
    }
}
