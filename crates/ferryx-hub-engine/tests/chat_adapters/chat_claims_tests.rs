    use ferryx_hub_engine::chat::claims::*;

    #[test]
    fn unclosed_measure_marker_keeps_rest_of_reply() {
        let text = "Result is ready [[measure [\"echo\", \"test\"] expect~\"test\" but forgot closing. And more text.";
        let (cleaned, claims) = strip_and_extract_claims(text);
        assert!(cleaned.contains("And more text."));
        assert!(cleaned.contains("[[measure"));
        assert!(claims.is_empty());

        let unbalanced = "Notice [[measure [\"echo\"] expect~\"say \"hi\"\" extra]] final words.";
        let (cleaned_unbalanced, claims_unbalanced) = strip_and_extract_claims(unbalanced);
        assert!(cleaned_unbalanced.contains("final words."));
        assert!(claims_unbalanced.is_empty());
    }

    #[test]
    fn a_measure_marker_is_stripped_like_omo() {
        let (cleaned, claims) =
            strip_and_extract_claims("CPU is fine. [[measure [\"uptime\"] expect~\"load\"]]\nnext");
        assert_eq!(cleaned, "CPU is fine.\nnext");
        assert_eq!(claims[0].argv, ["uptime"]);
    }
