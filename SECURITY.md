# Security Policy

## Supported versions
Only the latest released version receives fixes.

## Reporting a vulnerability
Please use GitHub's private "Report a vulnerability" (Security tab) instead of a public issue.
Expect an initial response within 7 days.

## Data handling notes
- All data stays local in a SQLite file; nothing is sent over the network.
- Common secret formats are masked before storage (`redact_secrets = true` by default), but redaction is best-effort. Treat the database as sensitive and protect it with filesystem permissions.
- Truncated `tool_result` entries are re-read from the original transcript, which is not redacted at the source.
