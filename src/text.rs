/// Normalizes CRLF (`\r\n`) and standalone CR (`\r`) into `\n`, and strips NUL (`\0`).
/// All other characters (Korean, `<`, `>`, `\`, etc.) are preserved verbatim.
pub fn normalize_newlines(text: &str) -> String {
    if !text.contains('\r') && !text.contains('\0') {
        return text.to_string();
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
    out
}

/// Flattens whitespace and control characters (`\r`, `\n`, `\t`, etc.) into single spaces
/// so titles and snippets never break terminal rendering on any OS.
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

/// Normalizes a file or directory path in an OS-independent way:
/// trims whitespace/quotes, converts `\` to `/`, preserves leading `//` (UNC),
/// uppercases Windows drive letters, and strips trailing `/` unless root.
pub fn normalize_cross_os_path(raw: &str) -> String {
    let mut current = raw.replace('\\', "/");
    loop {
        let trimmed = current.trim();
        let unquoted = if (trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2)
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 2)
        {
            trimmed[1..trimmed.len() - 1].trim()
        } else {
            trimmed
        };

        let mut s = unquoted.to_string();
        while s.ends_with('/') {
            let is_root_slash = s == "/";
            let is_drive_root = s.len() == 3
                && s.as_bytes()[0].is_ascii_alphabetic()
                && &s.as_bytes()[1..] == b":/";
            if is_root_slash || is_drive_root {
                break;
            }
            s.pop();
        }

        if s == current {
            break;
        }
        current = s;
    }

    if current.is_empty() {
        return String::new();
    }

    let is_unc = current.starts_with("//");

    let mut collapsed = String::with_capacity(current.len());
    if is_unc {
        collapsed.push_str("//");
    }

    let rest = if is_unc {
        current.trim_start_matches('/')
    } else {
        current.as_str()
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

    let bytes = collapsed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let upper_drive = (bytes[0] as char).to_ascii_uppercase();
        let mut with_drive = String::with_capacity(collapsed.len());
        with_drive.push(upper_drive);
        with_drive.push_str(&collapsed[1..]);
        collapsed = with_drive;
    }

    while collapsed.ends_with('/') {
        let is_root_slash = collapsed == "/";
        let is_drive_root = collapsed.len() == 3
            && collapsed.as_bytes()[0].is_ascii_alphabetic()
            && &collapsed.as_bytes()[1..] == b":/";
        if is_root_slash || is_drive_root {
            break;
        }
        collapsed.pop();
    }

    collapsed
}

/// Extracts a normalized project directory path from a file or directory argument,
/// skipping internal Antigravity brain/config directories.
pub fn extract_project_dir_cross_os(raw: &str, is_file_path: bool) -> Option<String> {
    let norm = normalize_cross_os_path(raw);
    if norm.is_empty() {
        return None;
    }

    let lower = norm.to_ascii_lowercase();
    if lower.contains("/.gemini/antigravity/") || lower.ends_with("/.gemini/antigravity") {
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
            } else if parent.len() == 2 && parent.as_bytes()[1] == b':' {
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
