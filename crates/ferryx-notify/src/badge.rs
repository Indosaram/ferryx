//! Badge label formatting shared across notification, dock, and tray domains.

/// Format an unread count into an application badge label.
///
/// Returns `Some(decimal_string)` when `count > 0`, and `None` when `count == 0`.
pub fn format_badge_label(count: u32) -> Option<String> {
    if count == 0 {
        None
    } else {
        Some(count.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::format_badge_label;

    #[test]
    fn badge_label_is_none_at_zero_and_decimal_above() {
        assert_eq!(format_badge_label(0), None);
        assert_eq!(format_badge_label(1).as_deref(), Some("1"));
        assert_eq!(format_badge_label(42).as_deref(), Some("42"));
    }
}
