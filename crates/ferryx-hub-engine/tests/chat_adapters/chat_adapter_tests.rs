    use ferryx_hub_engine::chat::adapter::*;
    use ferryx_hub_core::agent_control::AgentControl as _;

    #[test]
    fn text_is_split_at_the_limit_in_the_messengers_unit() {
        let parts = split_text(&"a".repeat(9000), 4096, LengthUnit::Utf16);
        assert_eq!(
            parts.iter().map(String::len).collect::<Vec<_>>(),
            [4096, 4096, 808]
        );
        // A line break in the second half of a full part is where it is cut.
        let text = format!("{}\n{}", "b".repeat(3000), "c".repeat(3000));
        let parts = split_text(&text, 4096, LengthUnit::Utf16);
        assert_eq!(parts, ["b".repeat(3000), "c".repeat(3000)]);
        // An emoji is two UTF-16 units and one character.
        let emoji = "😀".repeat(2049);
        let count = |unit, max| {
            split_text(&emoji, max, unit)
                .iter()
                .map(|part| part.chars().count())
                .collect::<Vec<_>>()
        };
        assert_eq!(count(LengthUnit::Utf16, 4096), [2048, 1]);
        assert_eq!(count(LengthUnit::Chars, 2000), [2000, 49]);
        assert!(split_text("  ", 10, LengthUnit::Chars).is_empty());
        assert_eq!(split_text("hi", 10, LengthUnit::Chars), ["hi"]);
    }
