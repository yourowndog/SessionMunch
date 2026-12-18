//! Deterministic normalized error-line fingerprints.
//!
//! P3 navigation aid: error evidence recurs across sessions with only volatile
//! detail (timestamps, PIDs, addresses, absolute paths) differing. A
//! *normalized fingerprint* groups those recurrences so "have we seen this
//! error before?" is answerable without an LLM.
//!
//! Contract (see the module tests for the executable form):
//! - **Derived only.** Fingerprinting is a pure read of the given text. The
//!   exact-text identity of an event (`event_id`, raw content, any exact
//!   SHA-256) is computed elsewhere and is never affected here.
//! - **Navigation, not identity.** Two events with the same fingerprint are
//!   *similar*, never *the same event*.
//! - **Volatile fields converge.** Timestamps, PIDs, hex addresses, and
//!   absolute paths are replaced with stable placeholders before hashing.
//! - **Distinct errors stay distinct.** The error class and message text are
//!   preserved verbatim, so different normalized failures remain distinguishable (barring a hash collision).
//! - **Idempotent.** Normalizing already-normalized text is a fixed point.
//! - **Non-errors are ignored.** Empty or non-error text yields `None` instead
//!   of a junk fingerprint.

use sha2::{Digest, Sha256};

/// Placeholder substituted for volatile timestamps.
const TS: &str = "<ts>";
/// Placeholder substituted for process identifiers.
const PID: &str = "<pid>";
/// Placeholder substituted for pointer/hex addresses.
const ADDR: &str = "<addr>";
/// Placeholder substituted for absolute filesystem paths.
const PATH: &str = "<path>";

/// Replace volatile detail (timestamps, PIDs, hex addresses, absolute paths)
/// with stable placeholders while preserving the error class and message.
///
/// Idempotent: the placeholders themselves do not match the substituted
/// patterns, so re-normalizing is a fixed point.
#[must_use]
pub fn normalize_error_text(raw: &str) -> String {
    // Order matters: timestamps first (longest, most structured), then paths
    // (before generic numbers so path components are consumed whole), then
    // addresses, then bare PIDs.
    let mut text = raw.to_string();

    // RFC 3339 / ISO 8601, with optional fractional seconds and zone:
    // 2026-12-17T10:52:33.123Z, 2026-12-17 10:52:33 +00:00
    text = regex_replace(
        &text,
        r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?",
        TS,
    );
    // Common log/CLI stamps: 12/Dec/2026:10:52:33 +0000, [10:52:33], 10:52:33.123
    text = regex_replace(
        &text,
        r"\d{1,2}/\w{3}/\d{4}:\d{2}:\d{2}:\d{2}(?:\s+[+-]\d{4})?",
        TS,
    );
    text = regex_replace(&text, r"\[\d{2}:\d{2}:\d{2}(?:\.\d+)?\]", TS);
    text = regex_replace(&text, r"\b\d{2}:\d{2}:\d{2}(?:\.\d+)?\b", TS);

    // Absolute POSIX and Windows paths.
    text = replace_posix_paths_outside_urls(&text);
    text = regex_replace(&text, r"\b[A-Za-z]:\\(?:[A-Za-z0-9._-]+\\?)+", PATH);

    // Hex addresses: 0x7f3a2b..., 0xdeadbeef (>= 4 hex digits).
    text = regex_replace(&text, r"\b0x[0-9a-fA-F]{4,}\b", ADDR);

    // Pids: `pid 1234`, `PID=1234`, `pid: 1234`.
    text = regex_replace(&text, r"(?i)\bpid[ =:]?\s*\d+\b", PID);

    text
}

/// Whether a line of event content looks like error evidence worth
/// fingerprinting. Deliberately conservative: only unmistakable markers count,
/// so ordinary prose that merely mentions a keyword in passing is left alone.
#[must_use]
pub fn is_error_like(raw: &str) -> bool {
    let text = raw.trim();
    if text.is_empty() {
        return false;
    }
    // Word-boundary markers of error output. `error`, `panic`, and `exception`
    // are the families SessionMunch evidence actually shows.
    regex_contains(text, r"(?i)\berror\b")
        || regex_contains(text, r"(?i)\bpanic(?:ked)?\b")
        || regex_contains(text, r"(?i)\bexception\b")
}

/// Normalized fingerprint for error-like text: the hex SHA-256 of the
/// normalized text, or `None` for empty / non-error content.
///
/// The fingerprint is a navigation signal only; the caller's exact-text
/// identity (e.g. an `event_id` derived from raw content) is computed
/// independently and is never influenced by this function.
#[must_use]
pub fn error_fingerprint(raw: &str) -> Option<String> {
    if !is_error_like(raw) {
        return None;
    }
    let normalized = normalize_error_text(raw);
    if normalized.trim().is_empty() {
        return None;
    }
    let digest = Sha256::digest(normalized.as_bytes());
    Some(hex(&digest))
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

// URL authorities and routes are meaningful error detail, not filesystem paths.
// Only normalize path-looking spans outside scheme:// URL tokens.
fn replace_posix_paths_outside_urls(text: &str) -> String {
    let urls = regex::Regex::new(r"[A-Za-z][A-Za-z0-9+.-]*://[^\s<>]+")
        .expect("internal URL regex invalid");
    // An absolute path starts at a token boundary: start of text or after
    // whitespace / opening punctuation. Without the boundary, slash-joined
    // message text (MIME types like `application/json`, relative paths
    // like `src/main.rs`) would collapse into the placeholder and erase
    // meaningful error detail. The boundary character is captured and
    // re-emitted verbatim (Rust regex has no lookbehind).
    const POSIX_PATH: &str = r"(^|[\s:(\[\x22'`=<])((?:/[A-Za-z0-9._-]+)+/?)";
    let mut result = String::with_capacity(text.len());
    let mut end = 0;
    for url in urls.find_iter(text) {
        result.push_str(&regex_replace(
            &text[end..url.start()],
            POSIX_PATH,
            "${1}<path>",
        ));
        result.push_str(url.as_str());
        end = url.end();
    }
    result.push_str(&regex_replace(&text[end..], POSIX_PATH, "${1}<path>"));
    result
}

fn regex_replace(text: &str, pattern: &str, replacement: &str) -> String {
    // Patterns here are compile-time constants owned by this module; a bad
    // pattern is a programmer error and panics loudly in tests.
    regex::Regex::new(pattern)
        .unwrap_or_else(|e| panic!("internal fingerprint regex {pattern:?} invalid: {e}"))
        .replace_all(text, replacement)
        .into_owned()
}

fn regex_contains(text: &str, pattern: &str) -> bool {
    regex::Regex::new(pattern)
        .unwrap_or_else(|e| panic!("internal fingerprint regex {pattern:?} invalid: {e}"))
        .is_match(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha256_hex(text: &str) -> String {
        hex(&Sha256::digest(text.as_bytes()))
    }

    #[test]
    fn empty_content_yields_no_fingerprint() {
        assert_eq!(error_fingerprint(""), None);
        assert_eq!(error_fingerprint("   \n\t "), None);
    }

    #[test]
    fn non_error_content_yields_no_fingerprint() {
        assert_eq!(error_fingerprint("Fix the upload bug"), None);
        assert_eq!(error_fingerprint("installed 3 packages"), None);
        // The word "error" must appear as a word, not a substring: "errorsome"
        // is not an error line.
        assert_eq!(error_fingerprint("errorsome prose"), None);
    }

    #[test]
    fn error_like_content_yields_a_fingerprint() {
        let fp = error_fingerprint("Error: cannot open /etc/app/config.toml").unwrap();
        assert_eq!(fp.len(), 64);
        assert!(
            fp.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
    }

    #[test]
    fn volatile_fields_converge_to_one_fingerprint() {
        let a = error_fingerprint(
            "Error E0432 at /usr/src/main.rs:12:5: unresolved import `foo`\n\
             pid 4821 at 2026-12-17T10:52:33Z, address 0x7ffd8c2b9a10",
        )
        .unwrap();
        let b = error_fingerprint(
            "Error E0432 at /home/sam/src/main.rs:12:5: unresolved import `foo`\n\
             pid 999999 at 2026-12-17T10:52:33Z, address 0x7ffd8c2b9a10",
        );
        // Direct convergence: only volatile detail differs.
        let c = error_fingerprint(
            "Error E0432 at /usr/src/main.rs:12:5: unresolved import `foo`\n\
             pid 77 at 2026-01-02T01:02:03.456Z, address 0x1a2b3c4d5e6f",
        )
        .unwrap();
        // Normalized forms are literally equal, not just hashed-equal.
        assert_eq!(
            normalize_error_text("panic at 2026-12-17T10:52:33Z pid 4821 0x7f001 /var/log/app.log"),
            normalize_error_text("panic at 2026-05-05T05:05:05Z pid 9 0x7f002 /tmp/x.log"),
        );
        assert_eq!(a, c);
        assert_eq!(a, b.unwrap());
    }

    #[test]
    fn distinct_errors_remain_distinct() {
        let a = error_fingerprint("Error: cannot open /etc/app/config.toml").unwrap();
        let b = error_fingerprint("Error: connection refused by example.com:443").unwrap();
        assert_ne!(a, b);
        // Different error classes with identical volatile shape stay distinct.
        let c = error_fingerprint("panic at 0x7ffd: called unwrap on None").unwrap();
        assert_ne!(a, c);
        assert_ne!(b, c);
    }

    #[test]
    fn url_hosts_stay_distinct_while_filesystem_paths_converge() {
        let alpha = "Error: request failed https://alpha.example.com/v1 at /var/log/one.log";
        let beta = "Error: request failed https://beta.example.com/v1 at /tmp/two.log";
        let same_host = "Error: request failed https://alpha.example.com/v1 at /tmp/two.log";
        assert_eq!(
            normalize_error_text(alpha),
            "Error: request failed https://alpha.example.com/v1 at <path>"
        );
        assert_eq!(error_fingerprint(alpha), error_fingerprint(same_host));
        assert_ne!(normalize_error_text(alpha), normalize_error_text(beta));
        assert_ne!(error_fingerprint(alpha), error_fingerprint(beta));
        assert_eq!(
            normalize_error_text(&normalize_error_text(alpha)),
            normalize_error_text(alpha)
        );
    }

    #[test]
    fn normalization_is_idempotent() {
        let raw = "Error E0432 at src/main.rs:12:5 pid 4821 0x7ffd8c2b9a10 2026-12-17T10:52:33Z";
        let once = normalize_error_text(raw);
        let twice = normalize_error_text(&once);
        assert_eq!(once, twice);
    }

    #[test]
    fn exact_sha_identity_is_independent_of_the_fingerprint() {
        // Two raw lines that converge on one normalized fingerprint still have
        // different exact SHA-256 identities over their raw text: the
        // fingerprint is navigation-only and can never stand in for identity.
        let a_raw = "Error: disk full on /dev/sda1 at 2026-12-17T10:52:33Z";
        let b_raw = "Error: disk full on /dev/sda1 at 2026-12-18T11:11:11Z";
        assert_eq!(error_fingerprint(a_raw), error_fingerprint(b_raw));
        assert_ne!(sha256_hex(a_raw), sha256_hex(b_raw));
    }

    #[test]
    fn fingerprinting_never_mutates_input() {
        let raw = "Error: cannot open /etc/app/config.toml";
        let before = raw.to_string();
        let _ = error_fingerprint(raw);
        let _ = normalize_error_text(raw);
        assert_eq!(raw, before);
    }

    #[test]
    fn slash_joined_text_is_not_a_path() {
        // MIME types and relative paths are meaningful error detail, not
        // volatile absolute paths: they must survive normalization and
        // keep distinct errors distinct.
        assert_eq!(
            normalize_error_text("Error: expected application/json"),
            "Error: expected application/json"
        );
        assert_ne!(
            error_fingerprint("Error: expected application/json"),
            error_fingerprint("Error: expected application/xml")
        );
        assert_eq!(
            normalize_error_text("Error E0432 at src/main.rs:12:5"),
            "Error E0432 at src/main.rs:12:5"
        );
        assert_ne!(
            error_fingerprint("Error: cannot parse src/alpha.rs"),
            error_fingerprint("Error: cannot parse src/beta.rs")
        );
        // Real absolute paths still converge, at any token boundary.
        assert_eq!(
            normalize_error_text("Error: cannot open /home/sam/projects/x.toml"),
            "Error: cannot open <path>"
        );
        assert_eq!(
            normalize_error_text("Error: cannot open (/var/log/app.log)"),
            "Error: cannot open (<path>)"
        );
        assert_eq!(
            error_fingerprint("Error: cannot open /home/sam/a.toml"),
            error_fingerprint("Error: cannot open /tmp/b.toml")
        );
    }

    #[test]
    fn placeholders_are_stable_across_os_styles() {
        // POSIX and Windows path spellings of the same error converge.
        let posix = normalize_error_text("Error: cannot read /home/sam/.config/app.toml");
        let windows = normalize_error_text("Error: cannot read C:\\Users\\sam\\.config\\app.toml");
        assert_eq!(posix, windows);
    }
}
