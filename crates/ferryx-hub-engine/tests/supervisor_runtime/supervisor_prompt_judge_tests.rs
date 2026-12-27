    use ferryx_hub_engine::supervisor::prompt_judge::*;
    use ferryx_hub_engine::supervisor::core_agent::SupervisorCore as _;

    #[test]
    fn a_verdict_is_one_strict_json_object() {
        let verdict = parse_verdict(r#"{"optionIndex":1,"confidence":0.9,"reason":"Bun only"}"#)
            .expect("a strict verdict parses");
        assert_eq!(verdict.option_index, 1);
        assert_eq!(verdict.reason, "Bun only");
        let bare = parse_verdict(r#" {"optionIndex":0,"confidence":1,"reason":""} "#)
            .expect("a bare verdict parses");
        assert_eq!(
            bare,
            JudgeVerdict {
                option_index: 0,
                confidence: 1.0,
                reason: String::new(),
            }
        );
    }

    #[test]
    fn prose_a_fence_or_a_missing_field_is_a_failure_not_a_guess() {
        for reply in [
            "I think option 1.",
            "```json\n{\"optionIndex\":1,\"confidence\":0.9,\"reason\":\"x\"}\n```",
            r#"{"optionIndex":1,"reason":"x"}"#,
            r#"{"optionIndex":1,"confidence":0.9}"#,
            r#"{"optionIndex":1,"confidence":0.9,"reason":"x","extra":1}"#,
            r#"{"optionIndex":1,"confidence":2,"reason":"x"}"#,
            r#"{"optionIndex":1,"confidence":-0.1,"reason":"x"}"#,
            r#"{"optionIndex":"1","confidence":0.9,"reason":"x"}"#,
            "",
            "{}",
        ] {
            assert!(parse_verdict(reply).is_err(), "{reply}");
        }
    }

    #[test]
    fn the_screen_block_keeps_the_last_lines_in_reading_order() {
        let screen = (1..=60)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let prompt = with_screen("## Prompt\n".to_owned(), &screen);
        assert!(prompt.contains("line 60\n"));
        assert!(prompt.contains("line 21\n"));
        assert!(!prompt.contains("line 20\n"), "{prompt}");
        assert!(prompt.find("line 21\n").unwrap() < prompt.find("line 60\n").unwrap());
        assert_eq!(with_screen("p".to_owned(), ""), "p");
    }
