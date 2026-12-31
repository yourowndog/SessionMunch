//! Small text helpers shared by every crate that renders output.

/// The first `max` characters of `text`, cut on a character boundary.
#[must_use]
pub fn truncate_chars(text: &str, max: usize) -> &str {
    text.char_indices()
        .nth(max)
        .map_or(text, |(cut, _)| &text[..cut])
}

/// `text` on one line with runs of whitespace collapsed, marked with `...`
/// when longer than `max` characters.
#[must_use]
pub fn one_line(text: &str, max: usize) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let head = truncate_chars(&joined, max);
    if head.len() == joined.len() {
        joined
    } else {
        format!("{head}...")
    }
}

/// Render a byte count for people: binary units, one decimal above bytes.
#[must_use]
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_line_collapses_whitespace_and_marks_a_cut() {
        assert_eq!(one_line(" a\n\tb ", 3), "a b");
        assert_eq!(one_line("héllo wörld", 2), "hé...");
        assert_eq!(truncate_chars("héllo", 2), "hé");
    }

    #[test]
    fn human_bytes_scales_and_keeps_exact_byte_counts_exact() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1024), "1.0 KiB");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(1024 * 1024), "1.0 MiB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }
}
