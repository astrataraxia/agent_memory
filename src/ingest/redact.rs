use regex::{Regex, RegexSet};
use std::borrow::Cow;
use std::sync::LazyLock;

const REDACTED_PRIVATE_KEY: &str = "[REDACTED_PRIVATE_KEY]";
const REDACTED_GITHUB_TOKEN: &str = "[REDACTED_GITHUB_TOKEN]";
const REDACTED_AUTH_TOKEN: &str = "$1$2[REDACTED_TOKEN]$3";
const REDACTED_LITERAL: &str = "[REDACTED]";

const ASSIGN_DOUBLE_QUOTED_PATTERN: &str = r#"(?i)\b([A-Za-z0-9_-]*(?:api[_-]?key|secret[_-]?key|access[_-]?key|access[_-]?token|refresh[_-]?token|auth[_-]?token|bot[_-]?token|client[_-]?secret|webhook[_-]?secret|signing[_-]?secret|jwt[_-]?secret|encryption[_-]?key|private[_-]?key|password|passwd|secret))\b(["']?\s*[:=]\s*)"([^\s"\r\n]{8,})"((?:[\s,;})\r\n]|$))"#;
const ASSIGN_SINGLE_QUOTED_PATTERN: &str = r#"(?i)\b([A-Za-z0-9_-]*(?:api[_-]?key|secret[_-]?key|access[_-]?key|access[_-]?token|refresh[_-]?token|auth[_-]?token|bot[_-]?token|client[_-]?secret|webhook[_-]?secret|signing[_-]?secret|jwt[_-]?secret|encryption[_-]?key|private[_-]?key|password|passwd|secret))\b(["']?\s*[:=]\s*)'([^\s'\r\n]{8,})'((?:[\s,;})\r\n]|$))"#;
const ASSIGN_UNQUOTED_PATTERN: &str = r#"(?i)\b([A-Za-z0-9_-]*(?:api[_-]?key|secret[_-]?key|access[_-]?key|access[_-]?token|refresh[_-]?token|auth[_-]?token|bot[_-]?token|client[_-]?secret|webhook[_-]?secret|signing[_-]?secret|jwt[_-]?secret|encryption[_-]?key|private[_-]?key|password|passwd|secret))\b(["']?\s*[:=]\s*)([^\[\$\(\s"',;}{][^\s"',;}{()]{7,})((?:[\s,;})\r\n]|$))"#;

const RULE_SPECS: &[(&str, &str)] = &[
    (
        r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----(?:[ \t]*\r?\n(?:[ \t]*(?:(?:Proc-Type|DEK-Info):[^\r\n]*|[A-Za-z0-9+/=]*)[ \t]*\r?\n)*[ \t]*|[ \t]+[A-Za-z0-9+/=]{16,}[ \t]+)-----END [A-Z0-9 ]*PRIVATE KEY-----",
        REDACTED_PRIVATE_KEY,
    ),
    (
        r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[ \t]*(?:(?:\r?\n[ \t]*(?:Proc-Type|DEK-Info):[^\r\n]*)+(?:\r?\n[ \t]*)?)?(?:\r?\n[ \t]*[A-Za-z0-9+/=]{16,}[ \t]*)+",
        REDACTED_PRIVATE_KEY,
    ),
    (
        r#"(?i)\b((?:postgres(?:ql)?|mysql|mariadb|mongodb(?:\+srv)?|redis|rediss|amqp|amqps|mssql|sqlserver)://[^:\s/@]*:)([^@\s'"`]+)(@)"#,
        "${1}[REDACTED]${3}",
    ),
    (
        r"\b(?:sk-(?:proj-|ant-api\d*-|svcacct-|or-v1-|live-|test-)?[A-Za-z0-9_-]{20,}|(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{20,})\b",
        "[REDACTED_API_KEY]",
    ),
    (
        r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b",
        REDACTED_GITHUB_TOKEN,
    ),
    (r"\bgithub_pat_[A-Za-z0-9_]{20,}\b", REDACTED_GITHUB_TOKEN),
    (r"\bglpat-[A-Za-z0-9_-]{20,}\b", "[REDACTED_GITLAB_TOKEN]"),
    (r"\bnpm_[A-Za-z0-9]{20,}\b", "[REDACTED_NPM_TOKEN]"),
    (r"\bpypi-[A-Za-z0-9_-]{20,}\b", "[REDACTED_PYPI_TOKEN]"),
    (r"\bhf_[A-Za-z0-9]{20,}\b", "[REDACTED_HF_TOKEN]"),
    (r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b", "[REDACTED_AWS_KEY]"),
    (r"\bAIza[0-9A-Za-z_-]{35}\b", "[REDACTED_GOOGLE_API_KEY]"),
    (
        r"\bxox[baprs]-[0-9A-Za-z-]{10,}\b",
        "[REDACTED_SLACK_TOKEN]",
    ),
    (
        r"(?i)\b(Bearer)(\s+)[A-Za-z0-9._~+/=-]{24,}([^A-Za-z0-9._~+/=-]|$)",
        REDACTED_AUTH_TOKEN,
    ),
    (
        r"(?i)\b(Basic)(\s+)[A-Za-z0-9+/=-]{24,}([^A-Za-z0-9._~+/=-]|$)",
        REDACTED_AUTH_TOKEN,
    ),
    (
        r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b",
        "[REDACTED_JWT]",
    ),
];

struct RedactRule {
    regex: Regex,
    replacement: &'static str,
}

struct Redactor {
    prefilter: RegexSet,
    rules: Vec<RedactRule>,
    assign_double_quoted: Regex,
    assign_single_quoted: Regex,
    assign_unquoted: Regex,
}

static REDACTOR: LazyLock<Redactor> = LazyLock::new(|| {
    let all_patterns = RULE_SPECS.iter().map(|(pat, _)| *pat).chain([
        ASSIGN_DOUBLE_QUOTED_PATTERN,
        ASSIGN_SINGLE_QUOTED_PATTERN,
        ASSIGN_UNQUOTED_PATTERN,
    ]);
    let prefilter =
        RegexSet::new(all_patterns).expect("static redaction RegexSet patterns must compile");
    let rules = RULE_SPECS
        .iter()
        .map(|(pat, replacement)| RedactRule {
            regex: Regex::new(pat).expect("static redaction pattern must compile"),
            replacement,
        })
        .collect();
    Redactor {
        prefilter,
        rules,
        assign_double_quoted: Regex::new(ASSIGN_DOUBLE_QUOTED_PATTERN)
            .expect("double-quoted assignment regex must compile"),
        assign_single_quoted: Regex::new(ASSIGN_SINGLE_QUOTED_PATTERN)
            .expect("single-quoted assignment regex must compile"),
        assign_unquoted: Regex::new(ASSIGN_UNQUOTED_PATTERN)
            .expect("unquoted assignment regex must compile"),
    }
});

fn is_already_redacted(val: &str) -> bool {
    val.starts_with('[') && val.ends_with(']')
}

fn is_double_quoted_env_ref(val: &str) -> bool {
    if let Some(inner) = val.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
        let name = inner.split([':', '-']).next().unwrap_or("");
        let bytes = name.as_bytes();
        return !bytes.is_empty()
            && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
            && bytes[1..]
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'_');
    }
    if let Some(name) = val.strip_prefix('$') {
        let bytes = name.as_bytes();
        return !bytes.is_empty()
            && (bytes[0].is_ascii_uppercase() || bytes[0] == b'_')
            && bytes[1..]
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_');
    }
    false
}

fn should_redact_quoted(val: &str, quote: char) -> bool {
    !is_already_redacted(val) && !(quote == '"' && is_double_quoted_env_ref(val))
}

fn is_plain_code_ident(seg: &str) -> bool {
    let bytes = seg.as_bytes();
    if bytes.is_empty() || !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return false;
    }
    if !bytes.iter().all(|b| b.is_ascii_alphabetic() || *b == b'_') {
        return false;
    }
    let mut prev_upper: Option<bool> = None;
    let mut transitions = 0usize;
    for &b in bytes {
        if b.is_ascii_alphabetic() {
            let is_upper = b.is_ascii_uppercase();
            if let Some(prev) = prev_upper {
                if prev != is_upper {
                    transitions += 1;
                    if transitions > 3 {
                        return false;
                    }
                }
            }
            prev_upper = Some(is_upper);
        } else {
            prev_upper = None;
        }
    }
    true
}

fn is_code_path_expr(val: &str) -> bool {
    for delim in [".", "::", "->"] {
        if val.contains(delim) {
            let mut count = 0usize;
            let all_idents = val.split(delim).all(|seg| {
                count += 1;
                is_plain_code_ident(seg)
            });
            return count >= 2 && all_idents;
        }
    }
    false
}

fn should_redact_unquoted(val: &str) -> bool {
    !is_already_redacted(val) && !val.eq_ignore_ascii_case("undefined") && !is_code_path_expr(val)
}

fn replace_filtered<'a>(
    regex: &Regex,
    input: &'a str,
    mut accept: impl FnMut(&str) -> bool,
    quote: Option<char>,
) -> Cow<'a, str> {
    let mut out: Option<String> = None;
    let mut written = 0usize;
    for caps in regex.captures_iter(input) {
        let Some(val) = caps.get(3) else {
            continue;
        };
        let Some(whole) = caps.get(0) else {
            continue;
        };
        // Avoid rewriting shell parameter expansions like `${API_KEY:-fallback}` as unquoted `KEY:-fallback`.
        if quote.is_none() && input[..whole.start()].ends_with("${") {
            continue;
        }
        if !accept(val.as_str()) {
            continue;
        }
        let buf = out.get_or_insert_with(|| String::with_capacity(input.len()));
        buf.push_str(&input[written..whole.start()]);
        if let Some(m1) = caps.get(1) {
            buf.push_str(m1.as_str());
        }
        if let Some(m2) = caps.get(2) {
            buf.push_str(m2.as_str());
        }
        if let Some(q) = quote {
            buf.push(q);
        }
        buf.push_str(REDACTED_LITERAL);
        if let Some(q) = quote {
            buf.push(q);
        }
        if let Some(m4) = caps.get(4) {
            buf.push_str(m4.as_str());
        }
        written = whole.end();
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&input[written..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(input),
    }
}

pub fn redact_secrets_cow(input: &str) -> Cow<'_, str> {
    if input.is_empty() || !REDACTOR.prefilter.is_match(input) {
        return Cow::Borrowed(input);
    }
    // Run the full ordered rule chain once any rule matches so cascading rewrites stay identical.
    let mut current: Cow<'_, str> = Cow::Borrowed(input);
    for rule in &REDACTOR.rules {
        if let Cow::Owned(replaced) = rule.regex.replace_all(&current, rule.replacement) {
            current = Cow::Owned(replaced);
        }
    }
    for (regex, quote, is_unquoted) in [
        (&REDACTOR.assign_double_quoted, Some('"'), false),
        (&REDACTOR.assign_single_quoted, Some('\''), false),
        (&REDACTOR.assign_unquoted, None, true),
    ] {
        let next = if is_unquoted {
            replace_filtered(regex, &current, should_redact_unquoted, None)
        } else {
            let q = quote.unwrap_or('"');
            replace_filtered(regex, &current, |v| should_redact_quoted(v, q), Some(q))
        };
        if let Cow::Owned(replaced) = next {
            current = Cow::Owned(replaced);
        }
    }
    current
}

pub fn redact_secrets(input: &str) -> String {
    redact_secrets_cow(input).into_owned()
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
    fn redacts_json_secrets_padded_basic_auth_and_stripe_underscore_keys() {
        let input = concat!(
            r#"run_command({"api_key":"my_very_long_secret_value_999","password":"SuperSecretPassword987654"})"#,
            "\n",
            r#"{"client_secret": "live_secret_value_12345678", "access_token": "tok_abcdefgh1234567890"}"#,
            "\n",
            "Authorization: Basic dXNlcjpwYXNzd29yZDEyMzQ==\n",
            "Authorization: Basic dXNlcjpwYXNzd29yZDEyMzQ1Njc4OTA=\n",
            "STRIPE=sk_",
            "live_51H1234567890abcdefghijklmno\n",
            "STRIPE_TEST=sk_",
            "test_51H1234567890abcdefghijklmno\n",
        );
        let out = redact_secrets(input);
        assert!(out.contains(r#""api_key":"[REDACTED]""#), "{}", out);
        assert!(out.contains(r#""password":"[REDACTED]""#), "{}", out);
        assert!(out.contains(r#""client_secret": "[REDACTED]""#), "{}", out);
        assert!(out.contains(r#""access_token": "[REDACTED]""#), "{}", out);
        assert!(!out.contains("my_very_long_secret_value_999"));
        assert!(!out.contains("SuperSecretPassword987654"));
        assert!(!out.contains("live_secret_value_12345678"));
        assert!(!out.contains("tok_abcdefgh1234567890"));
        assert!(
            out.contains(
                "Authorization: Basic [REDACTED_TOKEN]\nAuthorization: Basic [REDACTED_TOKEN]\n"
            ),
            "{}",
            out
        );
        assert!(!out.contains("dXNlcjpwYXNzd29yZA"));
        assert!(out.contains("STRIPE=[REDACTED_API_KEY]\n"), "{}", out);
        assert!(out.contains("STRIPE_TEST=[REDACTED_API_KEY]\n"), "{}", out);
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

    #[test]
    fn handles_empty_input_and_cascading_rules_identically() {
        assert_eq!(redact_secrets(""), "");
        assert_eq!(
            redact_secrets("password=redis://user:pass(word)@host"),
            "password=[REDACTED]"
        );
    }

    #[test]
    fn redacts_empty_username_credentialed_urls() {
        let input = "REDIS_URL=redis://:secret123@127.0.0.1:6379/0";
        assert_eq!(
            redact_secrets(input),
            "REDIS_URL=redis://:[REDACTED]@127.0.0.1:6379/0"
        );
        let plain = "REDIS_URL=redis://127.0.0.1:6379/0";
        assert_eq!(redact_secrets(plain), plain);
    }

    #[test]
    fn basic_auth_avoids_snake_case_false_positives_while_redacting_base64() {
        let prose = "basic authentication_handler_impl";
        assert_eq!(redact_secrets(prose), prose);

        let dotted = "basic authentication.handler.implementation";
        assert_eq!(redact_secrets(dotted), dotted);

        let real = "Authorization: Basic dXNlcjpwYXNzd29yZDEyMzQ1Njc4OTA=";
        assert_eq!(
            redact_secrets(real),
            "Authorization: Basic [REDACTED_TOKEN]"
        );

        let bearer = "Authorization: Bearer abcdef123456.ghijkl789012_mnopqr";
        assert_eq!(
            redact_secrets(bearer),
            "Authorization: Bearer [REDACTED_TOKEN]"
        );
    }

    #[test]
    fn pem_preserves_prose_between_doc_header_and_real_key_and_redacts_encrypted_pem() {
        let with_doc_prose = concat!(
            "Doc note: PEM headers start with -----BEGIN PRIVATE KEY-----\n",
            "This middle prose explains key rotation and must stay intact.\n",
            "-----BEGIN PRIVATE KEY-----\n",
            "MIIEowIBAAKCAQEAnFakeKeyBody1234567890\n",
            "-----END PRIVATE KEY-----\n"
        );
        let out = redact_secrets(with_doc_prose);
        assert!(
            out.contains("This middle prose explains key rotation and must stay intact."),
            "{}",
            out
        );
        assert!(out.contains("[REDACTED_PRIVATE_KEY]"), "{}", out);
        assert!(!out.contains("MIIEowIBAAKCAQEAnFakeKeyBody1234567890"));

        let encrypted_pem = concat!(
            "-----BEGIN RSA PRIVATE KEY-----\n",
            "Proc-Type: 4,ENCRYPTED\n",
            "DEK-Info: AES-128-CBC,0123456789ABCDEF0123456789ABCDEF\n",
            "\n",
            "MIIEowIBAAKCAQEAnEncryptedKeyBody1234567890\n",
            "-----END RSA PRIVATE KEY-----\n"
        );
        let out_enc = redact_secrets(encrypted_pem);
        assert_eq!(out_enc, "[REDACTED_PRIVATE_KEY]\n");

        let truncated_encrypted = concat!(
            "-----BEGIN RSA PRIVATE KEY-----\n",
            "Proc-Type: 4,ENCRYPTED\n",
            "DEK-Info: AES-128-CBC,0123456789ABCDEF0123456789ABCDEF\n",
            "\n",
            "MIIEowIBAAKCAQEAnTruncatedEncryptedKeyBody\n"
        );
        let out_trunc = redact_secrets(truncated_encrypted);
        assert_eq!(out_trunc, "[REDACTED_PRIVATE_KEY]\n");
    }

    #[derive(serde::Deserialize)]
    struct RedactCorpus {
        must_redact: Vec<MustRedactCase>,
        must_preserve: Vec<MustPreserveCase>,
    }

    #[derive(serde::Deserialize)]
    struct MustRedactCase {
        name: String,
        input: String,
        expected: String,
        leaked_substrings: Vec<String>,
    }

    #[derive(serde::Deserialize)]
    struct MustPreserveCase {
        name: String,
        input: String,
    }

    #[test]
    fn rule15_corpus_blocks_leaks_and_preserves_code_expressions() {
        let corpus: RedactCorpus =
            serde_json::from_str(include_str!("../../tests/fixtures/redact_corpus.json"))
                .expect("valid tests/fixtures/redact_corpus.json");

        for case in &corpus.must_redact {
            let out = redact_secrets(&case.input);
            assert_eq!(
                out, case.expected,
                "must_redact case '{}' failed",
                case.name
            );
            for leak in &case.leaked_substrings {
                assert!(
                    !out.contains(leak),
                    "must_redact case '{}' leaked '{}': {}",
                    case.name,
                    leak,
                    out
                );
            }
            assert_eq!(
                redact_secrets(&out),
                out,
                "must_redact case '{}' not idempotent",
                case.name
            );
        }

        for case in &corpus.must_preserve {
            let out = redact_secrets_cow(&case.input);
            assert_eq!(
                out.as_ref(),
                case.input,
                "must_preserve case '{}' was redacted: {}",
                case.name,
                out
            );
            assert!(
                matches!(out, Cow::Borrowed(_)),
                "must_preserve case '{}' allocated unnecessarily",
                case.name
            );
        }

        assert!(matches!(
            redact_secrets_cow("let password = config.password;"),
            Cow::Borrowed(_)
        ));
    }
}
