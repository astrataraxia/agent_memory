use agent_memory::domain::{EventInput, EventType, Role, SearchQuery, SessionKind, SessionRecord};
use agent_memory::ingest::normalize::{
    normalize_cross_os_path, normalize_newlines, sanitize_single_line,
};
use agent_memory::ingest::redact::redact_secrets;
use agent_memory::ingest::truncate::{
    ceil_char_boundary, floor_char_boundary, strip_base64_noise, truncate_head_tail,
};
use agent_memory::storage::query::tokenize_query;
use agent_memory::storage::Storage;
use proptest::prelude::*;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn prop_char_boundaries_valid_and_ordered(s in "\\PC*", idx in 0usize..2048) {
        let floor = floor_char_boundary(&s, idx);
        let ceil = ceil_char_boundary(&s, idx);

        prop_assert!(s.is_char_boundary(floor));
        prop_assert!(s.is_char_boundary(ceil));
        prop_assert!(floor <= idx.min(s.len()));
        prop_assert!(ceil >= idx.min(s.len()));
        prop_assert!(floor <= ceil);
        prop_assert!(ceil <= s.len());

        if s.is_char_boundary(idx.min(s.len())) {
            prop_assert_eq!(floor, idx.min(s.len()));
            prop_assert_eq!(ceil, idx.min(s.len()));
        }
    }

    #[test]
    fn prop_truncate_head_tail_safe_and_consistent(s in "\\PC*", max_bytes in 0usize..512) {
        let (out, truncated) = truncate_head_tail(&s, max_bytes);

        if max_bytes == 0 || s.len() <= max_bytes {
            prop_assert!(!truncated);
            prop_assert_eq!(out, s);
        } else if truncated {
            prop_assert!(out.contains("truncated"));
        } else {
            prop_assert_eq!(out, s);
        }
    }

    #[test]
    fn prop_strip_base64_noise_idempotent(s in "\\PC*") {
        let once = strip_base64_noise(&s);
        let twice = strip_base64_noise(&once);
        prop_assert_eq!(once, twice);
    }

    #[test]
    fn prop_normalize_newlines_clean_and_idempotent(s in "[\\PC\\r\\n\\x00]*") {
        let once = normalize_newlines(&s);
        prop_assert!(!once.contains('\r'));
        prop_assert!(!once.contains('\0'));
        let twice = normalize_newlines(&once);
        prop_assert_eq!(once, twice);
    }

    #[test]
    fn prop_sanitize_single_line_clean_and_idempotent(s in "\\PC*") {
        let once = sanitize_single_line(&s);
        prop_assert!(!once.starts_with(' '));
        prop_assert!(!once.ends_with(' '));
        prop_assert!(!once.contains("  "));
        prop_assert!(once.chars().all(|c| !c.is_control()));
        let twice = sanitize_single_line(&once);
        prop_assert_eq!(once, twice);
    }

    #[test]
    fn prop_normalize_cross_os_path_idempotent(s in "[a-zA-Z0-9_./\\\\: '\"-]{0,128}") {
        let once = normalize_cross_os_path(&s);
        prop_assert!(!once.contains('\\'));
        let twice = normalize_cross_os_path(&once);
        prop_assert_eq!(once, twice);
    }

    #[test]
    fn prop_redact_secrets_idempotent(s in "\\PC{0,256}") {
        let once = redact_secrets(&s);
        let twice = redact_secrets(&once);
        prop_assert_eq!(once, twice);
    }

    #[test]
    fn prop_tokenize_query_no_empty_or_nul(q in "\\PC{0,128}") {
        let tokens = tokenize_query(&q);
        for tok in tokens {
            prop_assert!(!tok.is_empty());
            prop_assert!(!tok.contains('\0'));
        }
    }

    #[test]
    fn prop_search_never_errors_or_panics_on_arbitrary_query(
        q in "[a-zA-Z0-9가-힣İ\"'\\-*():;^%_\\\\/ ]{0,80}"
    ) {
        let mut storage = Storage::open_in_memory().unwrap();
        let sess = SessionRecord {
            session_id: "prop-sess".into(),
            source_agent: "antigravity".into(),
            session_kind: Some(SessionKind::User),
            parent_session_id: None,
            project_path: Some("/tmp/project".into()),
            title: Some("Proptest session".into()),
            started_at: "2026-12-10T00:00:00Z".into(),
            updated_at: "2026-12-10T00:00:00Z".into(),
        };
        let events = [EventInput {
            session_id: "prop-sess".into(),
            external_id: "prop-1".into(),
            seq: 0,
            timestamp: "2026-12-10T00:00:00Z".into(),
            role: Role::User,
            event_type: EventType::Message,
            tool_name: None,
            content: format!("{} needle target 한국어 테스트", "İ".repeat(250)),
            content_size: 600,
            truncated: false,
            source_file: None,
            source_line: None,
            source_byte_offset: None,
            metadata_json: None,
        }];
        storage.write_batch(Some(&sess), &events, None).unwrap();

        let res = storage.search_with_meta(&SearchQuery {
            query: q,
            ..Default::default()
        });
        prop_assert!(res.is_ok(), "search failed: {:?}", res.err());
    }

    #[test]
    fn prop_search_excerpt_handles_unicode_case_expansion(
        prefix_count in 0usize..300,
        needle in "[a-z]{3,10}"
    ) {
        let mut storage = Storage::open_in_memory().unwrap();
        let sess = SessionRecord {
            session_id: "prop-excerpt".into(),
            source_agent: "antigravity".into(),
            session_kind: Some(SessionKind::User),
            parent_session_id: None,
            project_path: None,
            title: None,
            started_at: "2026-12-10T00:00:00Z".into(),
            updated_at: "2026-12-10T00:00:00Z".into(),
        };
        let content = format!("{} {}", "İ".repeat(prefix_count), needle);
        let events = [EventInput {
            session_id: "prop-excerpt".into(),
            external_id: "prop-ex-1".into(),
            seq: 0,
            timestamp: "2026-12-10T00:00:00Z".into(),
            role: Role::User,
            event_type: EventType::Message,
            tool_name: None,
            content_size: content.len() as i64,
            content,
            truncated: false,
            source_file: None,
            source_line: None,
            source_byte_offset: None,
            metadata_json: None,
        }];
        storage.write_batch(Some(&sess), &events, None).unwrap();

        let res = storage.search_with_meta(&SearchQuery {
            query: needle,
            ..Default::default()
        });
        prop_assert!(res.is_ok(), "search failed: {:?}", res.err());
    }
}
