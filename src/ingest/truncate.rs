/// Find the largest valid UTF-8 char boundary <= `index`.
pub fn floor_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut i = index;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Find the smallest valid UTF-8 char boundary >= `index`.
pub fn ceil_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut i = index;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// Truncates a string to `max_bytes` using a UTF-8 safe Head + Tail split.
/// Returns `(resulting_string, was_truncated)`.
pub fn truncate_head_tail(text: &str, max_bytes: usize) -> (String, bool) {
    if max_bytes == 0 || text.len() <= max_bytes {
        return (text.to_string(), false);
    }

    let head_budget = max_bytes / 2;
    let tail_budget = max_bytes.saturating_sub(head_budget);

    let head_end = floor_char_boundary(text, head_budget);
    let tail_start = ceil_char_boundary(text, text.len().saturating_sub(tail_budget));

    if head_end >= tail_start {
        return (text.to_string(), false);
    }

    let omitted = tail_start.saturating_sub(head_end);
    let head = &text[..head_end];
    let tail = &text[tail_start..];

    let combined = format!(
        "{}\n\n... [truncated {} bytes; call get_event_detail(full=true) to read original] ...\n\n{}",
        head, omitted, tail
    );
    (combined, true)
}

/// Strips massive inline base64 data URI blobs so they don't bloat FTS5 indexes.
pub fn strip_base64_noise(text: &str) -> String {
    if !text.contains("base64,") && text.len() < 4096 {
        return text.to_string();
    }

    let mut out = String::with_capacity(text.len().min(32_768));
    let mut rest = text;

    while let Some(pos) = rest.find("base64,") {
        let prefix_end = pos + "base64,".len();
        out.push_str(&rest[..prefix_end]);
        let after = &rest[prefix_end..];
        let blob_len = after
            .bytes()
            .take_while(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-')
            })
            .count();

        if blob_len >= 512 {
            out.push_str(&format!("[base64 omitted: {} bytes]", blob_len));
            rest = &after[blob_len..];
        } else {
            out.push_str(&after[..blob_len]);
            rest = &after[blob_len..];
        }
    }

    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_tail_preserves_korean_utf8_boundaries() {
        let korean = "가나다라마바사아자차카타파하".repeat(1000);
        let (out, truncated) = truncate_head_tail(&korean, 16 * 1024);
        assert!(truncated);
        assert!(out.starts_with("가나다"));
        assert!(out.ends_with("카타파하"));
        assert!(out.contains("truncated"));
    }

    #[test]
    fn head_tail_handles_4byte_emojis_and_mixed_scripts() {
        let mixed = "🚀한글A🔥".repeat(2000);
        for limit in [64, 65, 66, 67, 16 * 1024] {
            let (out, truncated) = truncate_head_tail(&mixed, limit);
            assert!(truncated);
            assert!(out.starts_with("🚀"));
            assert!(out.ends_with("🔥"));
        }
    }

    #[test]
    fn head_tail_noop_when_within_or_zero_limit() {
        let s = "짧은 한글 문자열";
        let (out1, t1) = truncate_head_tail(s, s.len());
        assert!(!t1);
        assert_eq!(out1, s);

        let (out2, t2) = truncate_head_tail(s, 0);
        assert!(!t2);
        assert_eq!(out2, s);
    }

    #[test]
    fn strip_base64_removes_large_payload() {
        let payload = "A".repeat(2000);
        let input = format!("prefix data:image/png;base64,{} suffix", payload);
        let cleaned = strip_base64_noise(&input);
        assert!(cleaned.contains("[base64 omitted: 2000 bytes]"));
        assert!(cleaned.ends_with(" suffix"));
    }

    #[test]
    fn strip_base64_keeps_short_and_strips_multiple_large_blobs() {
        let short_b64 = "ABCD1234==";
        let big1 = "X".repeat(600);
        let big2 = "Y".repeat(900);
        let input = format!(
            "a data:text/plain;base64,{} b data:image/png;base64,{} c data:image/jpeg;base64,{} end",
            short_b64, big1, big2
        );
        let cleaned = strip_base64_noise(&input);
        assert!(cleaned.contains(short_b64));
        assert!(cleaned.contains("[base64 omitted: 600 bytes]"));
        assert!(cleaned.contains("[base64 omitted: 900 bytes]"));
        assert!(cleaned.ends_with(" end"));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Proves that `floor_char_boundary` and `ceil_char_boundary` never panic and
    /// always return ordered valid UTF-8 boundaries for EVERY valid UTF-8 byte sequence
    /// up to 8 bytes and EVERY possible `usize` index (including 0 and `usize::MAX`).
    #[kani::proof]
    #[kani::unwind(10)]
    fn verify_char_boundaries_utf8_safe() {
        let bytes: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= bytes.len());
        let slice = &bytes[..len];
        if let Ok(s) = std::str::from_utf8(slice) {
            let idx: usize = kani::any();
            let floor = floor_char_boundary(s, idx);
            let ceil = ceil_char_boundary(s, idx);

            assert!(s.is_char_boundary(floor));
            assert!(s.is_char_boundary(ceil));
            assert!(floor <= ceil);
            assert!(ceil <= s.len());
            let clamped = if idx > s.len() { s.len() } else { idx };
            assert!(floor <= clamped);
            assert!(ceil >= clamped);
        }
    }

    /// Proves that the head/tail split arithmetic in `truncate_head_tail` never overflows,
    /// never panics, and guarantees valid non-overlapping UTF-8 slice boundaries for any
    /// valid UTF-8 string up to 8 bytes and any `max_bytes: usize`.
    #[kani::proof]
    #[kani::unwind(10)]
    fn verify_truncate_head_tail_boundaries_never_panic() {
        let bytes: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= bytes.len());
        let slice = &bytes[..len];
        if let Ok(s) = std::str::from_utf8(slice) {
            let max_bytes: usize = kani::any();
            if max_bytes == 0 || s.len() <= max_bytes {
                return;
            }
            let head_budget = max_bytes / 2;
            let tail_budget = max_bytes.saturating_sub(head_budget);
            let head_end = floor_char_boundary(s, head_budget);
            let tail_start = ceil_char_boundary(s, s.len().saturating_sub(tail_budget));

            assert!(s.is_char_boundary(head_end));
            assert!(s.is_char_boundary(tail_start));
            if head_end < tail_start {
                let head = &s[..head_end];
                let tail = &s[tail_start..];
                let omitted = tail_start.saturating_sub(head_end);
                assert!(head.len() + omitted + tail.len() == s.len());
            }
        }
    }
}
