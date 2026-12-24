use std::borrow::Cow;

pub fn normalize_newlines_cow(text: &str) -> Cow<'_, str> {
    if !text.contains('\r') && !text.contains('\0') {
        return Cow::Borrowed(text);
    }

    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\0' => {}
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            _ => out.push(ch),
        }
    }
    Cow::Owned(out)
}

pub fn normalize_newlines(text: &str) -> String {
    normalize_newlines_cow(text).into_owned()
}

/// Prevents titles and snippets from breaking terminal rendering on any OS.
pub fn sanitize_single_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_space = true;

    for ch in text.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }

    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn has_drive_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn strip_trailing_slashes(mut s: &str) -> &str {
    while s.ends_with('/') {
        let is_root_slash = s == "/";
        let is_drive_root = s.len() == 3 && has_drive_prefix(s);
        if is_root_slash || is_drive_root {
            break;
        }
        s = &s[..s.len() - 1];
    }
    s
}

fn is_antigravity_internal_path(path: &str) -> bool {
    const NEEDLE: &[u8] = b"/.gemini/antigravity";
    let bytes = path.as_bytes();
    bytes.windows(NEEDLE.len()).enumerate().any(|(i, window)| {
        window.eq_ignore_ascii_case(NEEDLE)
            && matches!(bytes.get(i + NEEDLE.len()), None | Some(b'/'))
    })
}

pub fn normalize_cross_os_path(raw: &str) -> String {
    let replaced = raw.replace('\\', "/");
    let mut slice = replaced.as_str();
    loop {
        let trimmed = slice.trim();
        let unquoted = if (trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2)
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 2)
        {
            trimmed[1..trimmed.len() - 1].trim()
        } else {
            trimmed
        };

        let next = strip_trailing_slashes(unquoted);
        if next == slice {
            break;
        }
        slice = next;
    }

    if slice.is_empty() {
        return String::new();
    }

    let is_unc = slice.starts_with("//");

    let mut collapsed = String::with_capacity(slice.len());
    if is_unc {
        collapsed.push_str("//");
    }

    let rest = if is_unc {
        slice.trim_start_matches('/')
    } else {
        slice
    };

    let mut prev_slash = false;
    for ch in rest.chars() {
        if ch == '/' {
            if !prev_slash {
                collapsed.push('/');
                prev_slash = true;
            }
        } else {
            collapsed.push(ch);
            prev_slash = false;
        }
    }

    if has_drive_prefix(&collapsed) {
        collapsed[..1].make_ascii_uppercase();
    }

    let final_len = strip_trailing_slashes(&collapsed).len();
    collapsed.truncate(final_len);
    collapsed
}

pub fn extract_project_dir_cross_os(raw: &str, is_file_path: bool) -> Option<String> {
    let norm = normalize_cross_os_path(raw);
    if norm.is_empty() || is_antigravity_internal_path(&norm) {
        return None;
    }

    if !is_file_path {
        return Some(norm);
    }

    match norm.rsplit_once('/') {
        Some((parent, _file)) => {
            if parent.is_empty() {
                if norm.starts_with('/') {
                    Some("/".to_string())
                } else {
                    None
                }
            } else if parent.len() == 2 && has_drive_prefix(parent) {
                Some(format!("{}/", parent))
            } else {
                Some(parent.to_string())
            }
        }
        None => None,
    }
}

pub fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_crlf_bare_cr_and_nul_without_touching_angles_or_backslash() {
        let raw = "첫줄\r\n둘째줄\r셋째줄\0 a < b && c > d C:\\path\\file";
        assert_eq!(
            normalize_newlines(raw),
            "첫줄\n둘째줄\n셋째줄 a < b && c > d C:\\path\\file"
        );
        assert!(matches!(
            normalize_newlines_cow("clean\ntext"),
            Cow::Borrowed(_)
        ));
        assert!(matches!(normalize_newlines_cow("a\r\nb"), Cow::Owned(_)));
    }

    #[test]
    fn sanitize_single_line_removes_cr_lf_tabs_and_control_chars() {
        let raw = "  제목\r\n줄바꿈\r단독CR\t탭\x07벨  ";
        assert_eq!(sanitize_single_line(raw), "제목 줄바꿈 단독CR 탭 벨");
    }

    #[test]
    fn cross_os_path_normalization_handles_windows_linux_and_unc() {
        assert_eq!(
            normalize_cross_os_path(r#""c:\Users\dev\repo\""#),
            "C:/Users/dev/repo"
        );
        assert_eq!(
            normalize_cross_os_path("  /home/user//project///  "),
            "/home/user/project"
        );
        assert_eq!(
            normalize_cross_os_path(r"\\server\share\folder\"),
            "//server/share/folder"
        );
        assert_eq!(normalize_cross_os_path(r"c:\"), "C:/");
        assert_eq!(normalize_cross_os_path("/"), "/");
    }

    #[test]
    fn extract_project_dir_handles_files_cwds_and_antigravity_internal() {
        assert_eq!(
            extract_project_dir_cross_os(r"c:\Users\dev\repo\src\main.rs", true).as_deref(),
            Some("C:/Users/dev/repo/src")
        );
        assert_eq!(
            extract_project_dir_cross_os(r"c:\Users\dev\repo", false).as_deref(),
            Some("C:/Users/dev/repo")
        );
        assert_eq!(
            extract_project_dir_cross_os("/home/dev/agent_memory", false).as_deref(),
            Some("/home/dev/agent_memory")
        );
        assert_eq!(
            extract_project_dir_cross_os(r"C:\main.rs", true).as_deref(),
            Some("C:/")
        );
        assert!(extract_project_dir_cross_os(
            r"C:\Users\me\.gemini\antigravity\brain\abc\logs\transcript.jsonl",
            true
        )
        .is_none());
    }

    #[test]
    fn short_id_truncates_utf8_safely() {
        assert_eq!(short_id("1234567890abcdef"), "12345678");
        assert_eq!(short_id("abc"), "abc");
    }
}
