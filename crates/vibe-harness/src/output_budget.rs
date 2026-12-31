//! Deterministic, UTF-8-safe head+tail truncation for tool output.
//!
//! Port of the sidecar's `OutputBudget.swift`. Keeping both ends matters for
//! command output: builds and test runs put the useful failure near the end
//! while their headers live at the top. The marker states exactly how many
//! bytes were omitted.

/// Trim `text` to at most `max_bytes` UTF-8 bytes, keeping head and tail and
/// inserting a marker that reports the omitted byte count.
pub(crate) fn trim(text: &str, max_bytes: usize) -> String {
    let limit = max_bytes;
    let data = text.as_bytes();
    if data.len() <= limit {
        return text.to_string();
    }

    // Reserve enough room for an informative marker; for tiny limits fall back
    // to a short head with the simple marker so the bound is still honoured.
    let minimum_marker = "\n… [truncated]";
    if limit < minimum_marker.len() {
        return safe_prefix(data, limit);
    }
    let marker_budget_probe = format!(
        "\n… [output truncated: {} bytes omitted; showing head + tail] …\n",
        data.len()
    );
    if limit < minimum_marker.len() + 32 || marker_budget_probe.len() + 32 >= limit {
        // Compact marker that still states the omitted byte count.
        let mut reserve = 24;
        while reserve < limit {
            let head = safe_prefix(data, limit - reserve);
            let omitted = data.len().saturating_sub(head.len());
            let marker = format!("\n… [{omitted} B omitted]");
            if head.len() + marker.len() <= limit {
                return format!("{head}{marker}");
            }
            reserve += 4;
        }
        let head_budget = limit.saturating_sub(minimum_marker.len());
        return format!("{}{}", safe_prefix(data, head_budget), minimum_marker);
    }

    let available = limit - marker_budget_probe.len();
    let mut head_budget = ((available * 3) / 4).max(1);
    let mut tail_budget = available.saturating_sub(head_budget).max(1);
    for _ in 0..16 {
        let head = safe_prefix(data, head_budget);
        let tail = safe_suffix(data, tail_budget);
        let omitted = data
            .len()
            .saturating_sub(head.len())
            .saturating_sub(tail.len());
        let marker = format!(
            "\n… [output truncated: {omitted} bytes omitted; showing head {} B + tail {} B] …\n",
            head.len(),
            tail.len()
        );
        let combined_len = head.len() + marker.len() + tail.len();
        if combined_len <= limit {
            return format!("{head}{marker}{tail}");
        }
        // Shrink whichever end still has room, using the *actual* UTF-8 byte
        // counts so a multi-byte boundary (or a longer final marker) can never
        // push us over the cap.
        let over = combined_len - limit;
        if head.len() > 1 {
            head_budget = head_budget
                .saturating_sub(over)
                .min(head.len().saturating_sub(over));
        } else if tail.len() > 1 {
            tail_budget = tail_budget
                .saturating_sub(over)
                .min(tail.len().saturating_sub(over));
        } else {
            return safe_prefix(data, limit);
        }
    }
    // Last-resort hard cap if the marker itself was unexpectedly large.
    let fallback_marker = "… [truncated] …";
    let budget = limit.saturating_sub(fallback_marker.len());
    let fallback_tail = budget / 4;
    let fallback_head = budget - fallback_tail;
    format!(
        "{}{}{}",
        safe_prefix(data, fallback_head),
        fallback_marker,
        safe_suffix(data, fallback_tail)
    )
}

fn safe_prefix(data: &[u8], bytes: usize) -> String {
    if bytes == 0 || data.is_empty() {
        return String::new();
    }
    let mut count = bytes.min(data.len());
    while count > 0 {
        if let Ok(text) = std::str::from_utf8(&data[..count]) {
            return text.to_string();
        }
        count -= 1;
    }
    String::new()
}

fn safe_suffix(data: &[u8], bytes: usize) -> String {
    if bytes == 0 || data.is_empty() {
        return String::new();
    }
    let mut count = bytes.min(data.len());
    while count > 0 {
        if let Ok(text) = std::str::from_utf8(&data[data.len() - count..]) {
            return text.to_string();
        }
        count -= 1;
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_text_passes_through_untouched() {
        assert_eq!(trim("hello", 100), "hello");
        assert_eq!(trim("", 100), "");
    }

    #[test]
    fn long_text_keeps_head_and_tail_with_honest_marker() {
        let text = format!("HEAD\n{}\nTAIL", "x".repeat(40_000));
        let trimmed = trim(&text, 2_000);
        assert!(trimmed.starts_with("HEAD"));
        assert!(trimmed.ends_with("TAIL"));
        assert!(trimmed.len() <= 2_000);
        assert!(trimmed.contains("bytes omitted"));
        assert!(trimmed.contains("head"));
        assert!(trimmed.contains("tail"));
        // Head + tail must preserve both boundaries.
        assert!(trimmed.contains("HEAD"));
        assert!(trimmed.contains("TAIL"));
    }

    #[test]
    fn tiny_limits_stay_bounded() {
        let text = "abcdef".repeat(100);
        for limit in [0usize, 1, 4, 13, 20] {
            let trimmed = trim(&text, limit);
            assert!(
                trimmed.len() <= limit,
                "limit {limit} produced {} bytes",
                trimmed.len()
            );
        }
    }
}
