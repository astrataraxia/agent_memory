use std::borrow::Cow;
use std::fmt::Write as _;

const BASE64_MARKER: &str = "base64,";
const MIN_BASE64_BLOB_BYTES: usize = 512;
const MAX_STRIP_INIT_CAPACITY: usize = 32_768;
const TRUNCATION_NOTICE_OVERHEAD_BYTES: usize = 96;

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

    let mut combined =
        String::with_capacity(head.len() + tail.len() + TRUNCATION_NOTICE_OVERHEAD_BYTES);
    combined.push_str(head);
    let _ = write!(
        combined,
        "\n\n... [truncated {} bytes; call get_event_detail(full=true) to read original] ...\n\n",
        omitted
    );
    combined.push_str(tail);
    (combined, true)
}

/// Truncates a `Cow<str>` to `max_bytes` without copying when no truncation is needed.
pub(crate) fn truncate_head_tail_cow(text: Cow<'_, str>, max_bytes: usize) -> (String, bool) {
    if max_bytes == 0 || text.len() <= max_bytes {
        return (text.into_owned(), false);
    }
    truncate_head_tail(&text, max_bytes)
}

/// Strips massive inline base64 data URI blobs so they don't bloat FTS5 indexes.
pub fn strip_base64_noise_cow(text: &str) -> Cow<'_, str> {
    let mut out: Option<String> = None;
    let mut written = 0usize;
    let mut cursor = 0usize;

    while let Some(rel_pos) = text[cursor..].find(BASE64_MARKER) {
        let blob_start = cursor + rel_pos + BASE64_MARKER.len();
        // Counting only ASCII base64 bytes guarantees `blob_start + blob_len` is a UTF-8 boundary.
        let blob_len = text[blob_start..]
            .bytes()
            .take_while(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-')
            })
            .count();

        if blob_len >= MIN_BASE64_BLOB_BYTES {
            let buf = out.get_or_insert_with(|| {
                String::with_capacity(text.len().min(MAX_STRIP_INIT_CAPACITY))
            });
            buf.push_str(&text[written..blob_start]);
            let _ = write!(buf, "[base64 omitted: {} bytes]", blob_len);
            written = blob_start + blob_len;
        }
        cursor = blob_start + blob_len;
    }

    match out {
        Some(mut buf) => {
            buf.push_str(&text[written..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(text),
    }
}

pub fn strip_base64_noise(text: &str) -> String {
    strip_base64_noise_cow(text).into_owned()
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

    #[test]
    fn strip_base64_handles_large_clean_text_and_utf8_after_blob() {
        let large_clean = "로그텍스트_".repeat(1000);
        assert!(matches!(
            strip_base64_noise_cow(&large_clean),
            Cow::Borrowed(_)
        ));
        assert_eq!(strip_base64_noise(&large_clean), large_clean);

        let payload = "Z".repeat(512);
        let input = format!("앞부분 data:image/png;base64,{}한글뒤부분", payload);
        assert_eq!(
            strip_base64_noise(&input),
            "앞부분 data:image/png;base64,[base64 omitted: 512 bytes]한글뒤부분"
        );
    }

    #[test]
    fn head_tail_handles_tiny_limits_on_multibyte_chars() {
        for limit in 1..=3 {
            let (out, truncated) = truncate_head_tail("🚀", limit);
            assert!(truncated);
            assert!(out.contains("[truncated 4 bytes;"));
        }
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
