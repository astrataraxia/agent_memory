#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentMeta {
    pub parent_session_id: String,
    pub brief: String,
}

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

/// Normalizes a file or directory path in an OS-independent way (pure string logic):
/// - trims whitespace and surrounding quotes
/// - converts `\` to `/`
/// - preserves leading `//` (UNC) while collapsing repeated `//` elsewhere
/// - uppercases Windows drive letter (`c:/...` -> `C:/...`)
/// - strips trailing `/` unless exact `"/"` or `"X:/"`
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
/// independent of whether the host OS is Linux or Windows.
/// Skips internal Antigravity brain/config directories.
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

/// Extracts the inner text of an outer envelope tag (e.g. `<USER_REQUEST>...</USER_REQUEST>`)
/// only when the trimmed text begins with `open_tag`, and matches the LAST `close_tag` (`rfind`)
/// so literal occurrences of `close_tag`, XML/HTML tags, or `<` / `>` inside the body are preserved intact.
pub fn extract_outer_envelope(raw: &str, open_tag: &str, close_tag: &str) -> Option<String> {
    let normalized = normalize_newlines(raw);
    let trimmed = normalized.trim();
    let after_open = trimmed.strip_prefix(open_tag)?;
    let close_idx = after_open.rfind(close_tag)?;
    Some(after_open[..close_idx].trim().to_string())
}

/// Parses an Antigravity subagent startup `SYSTEM_MESSAGE` to extract `parent_session_id` and brief.
/// Distinguishes subagent dispatches (`sender=<session_uuid>`) from background task notifications
/// (`sender=<session_uuid>/task-52` or `sender=system`).
pub fn parse_subagent_system_message(raw: &str) -> Option<SubagentMeta> {
    let normalized = normalize_newlines(raw);
    let open = "<SYSTEM_MESSAGE>";
    let close = "</SYSTEM_MESSAGE>";
    let start = normalized.find(open)?;
    let after_open = &normalized[start + open.len()..];
    let end = after_open.rfind(close)?;
    let inner = after_open[..end].trim();

    let msg_line = inner
        .lines()
        .find(|l| l.trim_start().starts_with("[Message]"))
        .unwrap_or(inner);

    let sender_idx = msg_line.find("sender=")?;
    let after_sender = &msg_line[sender_idx + "sender=".len()..];
    let sender = after_sender.split_whitespace().next().unwrap_or("").trim();

    if sender.is_empty() || sender.eq_ignore_ascii_case("system") || sender.contains('/') {
        return None;
    }

    let brief = if let Some(content_rel) = after_sender.find("content=") {
        after_sender[content_rel + "content=".len()..]
            .trim()
            .to_string()
    } else {
        inner.to_string()
    };

    if brief.is_empty() {
        return None;
    }

    Some(SubagentMeta {
        parent_session_id: sender.to_string(),
        brief,
    })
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
    fn outer_envelope_preserves_inner_literal_closing_tag_and_angles() {
        let raw = "<USER_REQUEST>\n본문에 </USER_REQUEST> 와 a < b && c > d 및 C:\\dir\\file 포함\r\n</USER_REQUEST>";
        let inner = extract_outer_envelope(raw, "<USER_REQUEST>", "</USER_REQUEST>").unwrap();
        assert_eq!(
            inner,
            "본문에 </USER_REQUEST> 와 a < b && c > d 및 C:\\dir\\file 포함"
        );
    }

    #[test]
    fn parses_subagent_system_message_and_ignores_task_notifications() {
        let subagent = "The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-07T00:58:05Z sender=3f76f02a-6b39-49ed-aaf2-dac962aa7507 priority=MESSAGE_PRIORITY_HIGH content=Read ALL lines of `C:\\repo\\file.md`\n</SYSTEM_MESSAGE>";
        let meta = parse_subagent_system_message(subagent).unwrap();
        assert_eq!(
            meta.parent_session_id,
            "3f76f02a-6b39-49ed-aaf2-dac962aa7507"
        );
        assert!(meta.brief.starts_with("Read ALL lines of"));

        let task_notif = "<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-07T06:08:05Z sender=9e4b4597-dacf-4f2a-bdd4-64cff4ac6b1c/task-52 priority=MESSAGE_PRIORITY_HIGH content=Task finished\n</SYSTEM_MESSAGE>";
        assert!(parse_subagent_system_message(task_notif).is_none());
    }
}
