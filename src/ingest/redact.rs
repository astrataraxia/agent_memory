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
            // Full PEM private key block
            RedactRule {
                regex: Regex::new(
                    r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
                )
                .unwrap(),
                replacement: "[REDACTED_PRIVATE_KEY]",
            },
            // Truncated/unclosed PEM private key (header followed by base64 key body lines)
            RedactRule {
                regex: Regex::new(
                    r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----(?:\r?\n[A-Za-z0-9+/=]{16,})+",
                )
                .unwrap(),
                replacement: "[REDACTED_PRIVATE_KEY]",
            },
            // Database / broker connection URLs with embedded credentials (preserve scheme/user/host)
            RedactRule {
                regex: Regex::new(
                    r#"(?i)\b((?:postgres(?:ql)?|mysql|mariadb|mongodb(?:\+srv)?|redis|rediss|amqp|amqps|mssql|sqlserver)://[^:\s/@]+:)([^@\s'"`]+)(@)"#,
                )
                .unwrap(),
                replacement: "${1}[REDACTED]${3}",
            },
            // OpenAI / Anthropic / Stripe-style sk- keys
            RedactRule {
                regex: Regex::new(r"\bsk-(?:proj-|ant-api\d*-|live-|test-)?[A-Za-z0-9_-]{20,}\b")
                    .unwrap(),
                replacement: "[REDACTED_API_KEY]",
            },
            // GitHub tokens
            RedactRule {
                regex: Regex::new(r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b").unwrap(),
                replacement: "[REDACTED_GITHUB_TOKEN]",
            },
            RedactRule {
                regex: Regex::new(r"\bgithub_pat_[A-Za-z0-9_]{20,}\b").unwrap(),
                replacement: "[REDACTED_GITHUB_TOKEN]",
            },
            // GitLab / npm / PyPI / HuggingFace tokens
            RedactRule {
                regex: Regex::new(r"\bglpat-[A-Za-z0-9_-]{20,}\b").unwrap(),
                replacement: "[REDACTED_GITLAB_TOKEN]",
            },
            RedactRule {
                regex: Regex::new(r"\bnpm_[A-Za-z0-9]{20,}\b").unwrap(),
                replacement: "[REDACTED_NPM_TOKEN]",
            },
            RedactRule {
                regex: Regex::new(r"\bpypi-[A-Za-z0-9_-]{20,}\b").unwrap(),
                replacement: "[REDACTED_PYPI_TOKEN]",
            },
            RedactRule {
                regex: Regex::new(r"\bhf_[A-Za-z0-9]{20,}\b").unwrap(),
                replacement: "[REDACTED_HF_TOKEN]",
            },
            // AWS Access Key IDs
            RedactRule {
                regex: Regex::new(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b").unwrap(),
                replacement: "[REDACTED_AWS_KEY]",
            },
            // Google API keys
            RedactRule {
                regex: Regex::new(r"\bAIza[0-9A-Za-z_-]{35}\b").unwrap(),
                replacement: "[REDACTED_GOOGLE_API_KEY]",
            },
            // Slack tokens
            RedactRule {
                regex: Regex::new(r"\bxox[baprs]-[0-9A-Za-z-]{10,}\b").unwrap(),
                replacement: "[REDACTED_SLACK_TOKEN]",
            },
            // Authorization headers (Bearer / Basic)
            RedactRule {
                regex: Regex::new(r"(?i)\b(Bearer|Basic)\s+[A-Za-z0-9._~+/=-]{24,}\b").unwrap(),
                replacement: "$1 [REDACTED_TOKEN]",
            },
            // Standalone JWTs (header.payload.signature)
            RedactRule {
                regex: Regex::new(
                    r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b",
                )
                .unwrap(),
                replacement: "[REDACTED_JWT]",
            },
            // Prefixed or bare .env / config secret assignments (skips env var refs $VAR and function calls)
            RedactRule {
                regex: Regex::new(
                    r#"(?i)\b([A-Za-z0-9_-]*(?:api[_-]?key|secret[_-]?key|access[_-]?key|access[_-]?token|refresh[_-]?token|auth[_-]?token|bot[_-]?token|client[_-]?secret|webhook[_-]?secret|signing[_-]?secret|jwt[_-]?secret|encryption[_-]?key|private[_-]?key|password|passwd|secret))\b(\s*[:=]\s*["']?)([^\[\$\(\s"',;}{][^\s"',;}{()]{7,})(["']?(?:[\s,;}\r\n]|$))"#,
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

    #[test]
    fn redacts_truncated_pem_db_urls_jwt_provider_tokens_and_prefixed_env_vars() {
        let input = concat!(
            "-----BEGIN EC PRIVATE KEY-----\nMHcCAQEEIPartialTruncatedKeyBody1234567890\n",
            "DATABASE_URL=postgres://admin:S3cr3tPass!@db.internal:5432/prod\n",
            "MONGO=mongodb+srv://svc:MyMongoPass99@cluster0.example.net/app\n",
            "REDIS=redis://default:redis_secret_pw@127.0.0.1:6379/0\n",
            "token=eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c\n",
            "glpat-1234567890abcdefghij\n",
            "npm_1234567890abcdefghij1234567890ab\n",
            "pypi-AgEIcHlwaS5vcmcCJDEyMzQ1Njc4OTA\n",
            "hf_abcdefghijklmnopqrstuvwxyz123456\n",
            "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY\n",
            "JWT_SECRET=super_secret_jwt_signing_key_2026\n",
            "STRIPE_WEBHOOK_SECRET=\"whsec_1234567890abcdef\"\n",
            "REDIS_PASSWORD=prod_redis_pw_999\n"
        );
        let out = redact_secrets(input);

        assert!(out.contains("[REDACTED_PRIVATE_KEY]"));
        assert!(!out.contains("PartialTruncatedKeyBody"));

        assert!(out.contains("postgres://admin:[REDACTED]@db.internal:5432/prod"));
        assert!(out.contains("mongodb+srv://svc:[REDACTED]@cluster0.example.net/app"));
        assert!(out.contains("redis://default:[REDACTED]@127.0.0.1:6379/0"));
        assert!(!out.contains("S3cr3tPass"));
        assert!(!out.contains("MyMongoPass99"));

        assert!(out.contains("token=[REDACTED_JWT]"));
        assert!(out.contains("[REDACTED_GITLAB_TOKEN]"));
        assert!(out.contains("[REDACTED_NPM_TOKEN]"));
        assert!(out.contains("[REDACTED_PYPI_TOKEN]"));
        assert!(out.contains("[REDACTED_HF_TOKEN]"));

        assert!(out.contains("AWS_SECRET_ACCESS_KEY=[REDACTED]"));
        assert!(out.contains("JWT_SECRET=[REDACTED]"));
        assert!(out.contains("STRIPE_WEBHOOK_SECRET=\"[REDACTED]\""));
        assert!(out.contains("REDIS_PASSWORD=[REDACTED]"));
        assert!(!out.contains("wJalrXUtnFEMI"));
        assert!(!out.contains("super_secret_jwt_signing_key"));
    }

    #[test]
    fn preserves_env_var_references_code_calls_and_credential_free_urls() {
        let input = concat!(
            "OPENAI_API_KEY=$OPENAI_API_KEY\n",
            "let client_secret = env::var(\"CLIENT_SECRET\");\n",
            "DATABASE_URL=postgres://localhost:5432/agent_memory\n",
            "redact_secrets = false\n",
            "header note: -----BEGIN RSA PRIVATE KEY----- is a PEM header\n"
        );
        let out = redact_secrets(input);
        assert_eq!(out, input);
    }
}
