# Derived error fingerprints (P3)

The session event ledger adds `error_fingerprint` to `metadata_json` for error-like
content in newly appended events and mirrored hook observations. It is a
navigation hint, not an event identity, deduplication key, or exact-match key.
The source-derived `event_id`, stored content, and any caller-computed exact
SHA-256 remain unchanged. Existing rows are not backfilled; no migration is
required. Null metadata on an error becomes an object with this key; unrelated
object keys are retained. Non-error content receives no new key.

The core utility `sessionmunch_core::error_fingerprint` deterministically
replaces recognized timestamps, PIDs, hexadecimal addresses, and absolute
POSIX/Windows paths with stable placeholders, then hashes the normalized text
as URL authority and route text is preserved rather than mistaken for a filesystem path.
with SHA-256. Error class and message words remain distinct. Normalization is
idempotent; unrecognized formats retain their literal text rather than being
guessed away. Error detection conservatively requires a whole-word `error`,
`panic`/`panicked`, or `exception` marker. A matching fingerprint means only
that two normalized lines resemble one another; it does not establish that
both came from the same event. This is not an index, ranking change, or query
API; callers may read the metadata on returned events.
