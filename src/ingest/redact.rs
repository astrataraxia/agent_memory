use regex::Regex;
use std::borrow::Cow;
use std::sync::OnceLock;

struct RedactRule {
    regex: Regex,
    replacement: &'static str,
}

fn rules() -> &'static [RedactRule] {
    static RULES: OnceLock<Vec<RedactRule>> = OnceLock::new();
    RULES.get_or_init(|| {
        vec![
            RedactRule {
                regex: Regex::new(
                    r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
                )
                .unwrap(),
                replacement: "[REDACTED_PRIVATE_KEY]",
            },
            RedactRule {
                regex: Regex::new(r"\bsk-(?:proj-|ant-api\d*-|live-|test-)?[A-Za-z0-9_-]{20,}\b")
                    .unwrap(),
                replacement: "[REDACTED_API_KEY]",
            },
            RedactRule {
                regex: Regex::new(r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b").unwrap(),
                replacement: "[REDACTED_GITHUB_TOKEN]",
            },
            RedactRule {
                regex: Regex::new(r"\bgithub_pat_[A-Za-z0-9_]{20,}\b").unwrap(),
                replacement: "[REDACTED_GITHUB_TOKEN]",
            },
            RedactRule {
                regex: Regex::new(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b").unwrap(),
                replacement: "[REDACTED_AWS_KEY]",
            },
            RedactRule {
                regex: Regex::new(r"\bAIza[0-9A-Za-z_-]{35}\b").unwrap(),
                replacement: "[REDACTED_GOOGLE_API_KEY]",
            },
            RedactRule {
                regex: Regex::new(r"\bxox[baprs]-[0-9A-Za-z-]{10,}\b").unwrap(),
                replacement: "[REDACTED_SLACK_TOKEN]",
            },
            RedactRule {
                regex: Regex::new(r"(?i)\b(Bearer|Basic)\s+[A-Za-z0-9._~+/=-]{24,}\b").unwrap(),
                replacement: "$1 [REDACTED_TOKEN]",
            },
            RedactRule {
                regex: Regex::new(
                    r#"(?i)\b(api[_-]?key|secret[_-]?key|access[_-]?token|refresh[_-]?token|client[_-]?secret|db[_-]?password|password)\b(\s*[:=]\s*["']?)([^\s"',;}{]{12,})(["']?)"#,
                )
                .unwrap(),
                replacement: "$1$2[REDACTED]$4",
            },
        ]
    })
}

pub fn redact_secrets(input: &str) -> String {
    let mut current: Cow<'_, str> = Cow::Borrowed(input);
    for rule in rules() {
        if let Cow::Owned(replaced) = rule.regex.replace_all(&current, rule.replacement) {
            current = Cow::Owned(replaced);
        }
    }
    current.into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_common_keys_and_preserves_normal_text() {
        let input = "키 테스트: sk-proj-abcdefghijklmnopqrstuvwxyz123456 그리고 AKIAIOSFODNN7EXAMPLE 및 Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.payload.sig 끝";
        let out = redact_secrets(input);
        assert!(out.contains("[REDACTED_API_KEY]"));
        assert!(out.contains("[REDACTED_AWS_KEY]"));
        assert!(out.contains("Bearer [REDACTED_TOKEN]"));
        assert!(out.starts_with("키 테스트: "));
        assert!(out.ends_with(" 끝"));
    }

    #[test]
    fn does_not_redact_short_normal_words() {
        let input = "password = short or api_key: test";
        let out = redact_secrets(input);
        assert_eq!(out, input);
    }

    #[test]
    fn redacts_pem_github_google_slack_and_secret_assignments() {
        let input = concat!(
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEAnFakeKeyBody\n-----END RSA PRIVATE KEY-----\n",
            "ghp_1234567890abcdefghij1234567890abcdef\n",
            "github_pat_11AAAAAA00000000000000_abcdefghijklmnopqrstuvwxyz\n",
            "AIzaSyD-1234567890abcdefGHIJKLMNopqrstu\n",
            "xoxb-", "123456789012-123456789012-abcdefghijklmnop\n",
            "db_password=\"SuperSecretPassword987654!\"\n",
            "api_key: my_very_long_secret_value_999\n"
        );
        let out = redact_secrets(input);
        assert!(out.contains("[REDACTED_PRIVATE_KEY]"));
        assert!(out.contains("[REDACTED_GITHUB_TOKEN]"));
        assert!(out.contains("[REDACTED_GOOGLE_API_KEY]"));
        assert!(out.contains("[REDACTED_SLACK_TOKEN]"));
        assert!(out.contains("db_password=\"[REDACTED]\""));
        assert!(out.contains("api_key: [REDACTED]"));
        assert!(!out.contains("MIIEowIBAAKCAQEAnFakeKeyBody"));
        assert!(!out.contains("SuperSecretPassword987654"));
    }
}
