    use ferryx_hub_engine::lanes::checks::*;

    fn refused(spec: &str) -> String {
        admitted_check(spec).expect_err(spec)
    }

    #[test]
    fn every_typed_kind_parses_and_is_admitted() {
        let accepted = [
            r#"command ["cargo","test","-p","ferryx-hub"]"#,
            r#"{"kind":"command","argv":["cargo","test"],"cwd":"crates/hub","timeout_secs":120,"stdout_pattern":"test result: ok"}"#,
            "pr_merged acme/app#12",
            "pr_merged acme/app branch=feat/fix",
            r#"{"kind":"pr_merged","repo":"acme/app","number":3}"#,
            "merged acme/app#12",
            &format!("file_hash out/report.json sha256={}", "a".repeat(64)),
            r#"{"kind":"json_field","path":"out/status.json","pointer":"/ok","equals":"true"}"#,
            "http https://example.com/health status=200 body=ok",
            r#"{"kind":"http","url":"https://example.com","body_pattern":"up"}"#,
            "owner_confirms Does the new logo look right?",
        ];
        for spec in accepted {
            let signal = admitted_check(spec).unwrap_or_else(|error| panic!("{spec}: {error}"));
            assert_eq!(stored_check(&canonical(&signal)), Some(signal), "{spec}");
        }
    }

    #[test]
    fn agent_creatable_signals_are_refused() {
        assert!(refused("file done.txt").contains("exists"));
        assert!(refused("file result.txt").contains("exists"));
        let sha = "b".repeat(64);
        assert!(refused(&format!("file_hash .omo/x.ready sha256={sha}")).contains("marker"));
        assert!(refused(&format!("file_hash /tmp/out sha256={sha}")).contains("outside"));
        assert!(refused(&format!("file_hash ../out sha256={sha}")).contains(".."));
        assert!(refused(r#"command ["sh","-c","cargo test"]"#).contains("shell"));
        assert!(refused(r#"command ["test","-f","out.txt"]"#).contains("without proving"));
        assert!(refused(r#"command ["cat","/tmp/result"]"#).contains("temp"));
        assert!(refused(r#"command ["grep","ok","done.txt"]"#).contains("marker"));
        assert!(
            refused(r#"{"kind":"command","argv":["cargo","test"],"timeout_secs":600}"#)
                .contains("timeout")
        );
        assert!(
            refused(r#"{"kind":"command","argv":["cargo","test"],"cwd":"/etc"}"#)
                .contains("outside")
        );
        assert!(refused("owner_confirms").contains("question"));
        assert!(refused("closed acme/app#3").contains("not checks"));
    }

    /// A refusal quoting the syntax for a long requirement still fits the work tool's message
    /// cap, so the model sees every accepted form.
    #[test]
    fn the_syntax_fits_a_refusal_whole() {
        let refusal = format!(
            "requirement r12 ({}) has no check Ferryx can run, so it could never be verified. {CHECK_SYNTAX}",
            quoted_requirement(&"word ".repeat(100))
        );
        assert!(
            refusal.chars().count() <= ferryx_hub_engine::supervisor::fault::FAULT_DETAIL_MAX_CHARS,
            "{}",
            refusal.chars().count()
        );
    }

    #[test]
    fn invalid_specs_say_what_is_wrong() {
        assert!(refused("tests pass").contains("unknown signal kind"));
        assert!(refused(r#"{"kind":"command"}"#).contains("does not parse"));
        assert!(refused("pr_merged acme#12").contains("owner/repo"));
        assert!(refused("http ftp://x").contains("http(s)"));
    }

    #[test]
    fn an_inline_check_is_split_from_its_requirement() {
        assert_eq!(
            split_inline(r#"tests pass | check: command ["cargo","test"]"#),
            ("tests pass", Some(r#"command ["cargo","test"]"#))
        );
        assert_eq!(split_inline(" plain prose "), ("plain prose", None));
    }
