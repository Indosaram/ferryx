    use std::collections::HashSet;

    use ferryx_hub_engine::chat::session::SessionKey;

    fn discord_key(thread_id: Option<&str>) -> SessionKey {
        SessionKey::new("discord", Some("guild-1"), "channel-2", thread_id, "user-3")
    }

    #[test]
    fn derives_stable_key_from_every_routing_dimension() {
        let key = discord_key(Some("thread-4"));

        assert_eq!(
            key.storage_key(),
            "7:discord|7:guild-1|9:channel-2|8:thread-4|0:"
        );
        assert_eq!(key.to_string(), key.storage_key());
    }

    #[test]
    fn bot_identity_partitions_discord_sessions_without_breaking_legacy_keys() {
        let legacy = discord_key(Some("thread-4"));
        let bot_a = legacy.clone().with_bot_id("42");
        let bot_b = legacy.clone().with_bot_id("84");

        assert_eq!(
            legacy.storage_key(),
            "7:discord|7:guild-1|9:channel-2|8:thread-4|0:"
        );
        assert_eq!(
            bot_a.storage_key(),
            "7:discord|7:guild-1|9:channel-2|8:thread-4|0:|2:42"
        );
        assert_ne!(bot_a.storage_key(), bot_b.storage_key());
    }

    #[test]
    fn dm_session_key_includes_user_and_guild_session_key_excludes_user() {
        let dm_key = SessionKey::new(
            "discord",
            None::<String>,
            "dm-chan",
            None::<String>,
            "user-123",
        );
        assert_eq!(dm_key.user_id, "user-123");
        assert_eq!(dm_key.storage_key(), "7:discord|-|7:dm-chan|-|8:user-123");

        let guild_alice = SessionKey::new(
            "discord",
            Some("guild-1"),
            "chan-2",
            None::<String>,
            "alice",
        );
        let guild_bob =
            SessionKey::new("discord", Some("guild-1"), "chan-2", None::<String>, "bob");
        assert_eq!(guild_alice, guild_bob);
        assert_eq!(guild_alice.storage_key(), guild_bob.storage_key());
        assert_eq!(
            guild_alice.storage_key(),
            "7:discord|7:guild-1|6:chan-2|-|0:"
        );
    }

    #[test]
    fn differentiates_absent_values_and_separator_like_content() {
        let absent_thread = discord_key(None);
        let empty_thread = discord_key(Some(""));
        let first = SessionKey::new("a|1:b", None::<String>, "c", None::<String>, "d");
        let second = SessionKey::new("a", Some("1:b"), "c", None::<String>, "d");

        assert_ne!(absent_thread, empty_thread);
        assert_ne!(absent_thread.storage_key(), empty_thread.storage_key());
        assert_ne!(first.storage_key(), second.storage_key());
    }

    #[test]
    fn supports_hash_based_session_lookup_and_serde_round_trip() {
        let key = discord_key(Some("thread-4")).with_bot_id("42");
        let mut sessions = HashSet::new();
        sessions.insert(key.clone());

        assert!(sessions.contains(&key));
        let json = serde_json::to_string(&key).expect("session key should serialize");
        let decoded: SessionKey =
            serde_json::from_str(&json).expect("session key should deserialize");
        assert_eq!(decoded, key);
    }

    #[test]
    fn deserializes_pre_identity_session_keys() {
        let json = r#"{"platform":"discord","guild_id":null,"channel_id":"7","thread_id":null,"user_id":"10"}"#;
        let decoded: SessionKey = serde_json::from_str(json).unwrap();
        assert_eq!(decoded.bot_id, None);
    }

    #[test]
    fn storage_key_strict_inverse_round_trip() {
        let cases = vec![
            discord_key(Some("thread-4")),
            discord_key(Some("thread-4")).with_bot_id("42"),
            discord_key(None).with_bot_id("84"),
            SessionKey::new("a|1:b", None::<String>, "c", None::<String>, "d"),
            SessionKey::new(
                "complex:plat",
                Some("guild:1|2"),
                "chan|3:4",
                Some("thr"),
                "user-9",
            )
            .with_bot_id("bot:app|42"),
            SessionKey::new("utf8", Some("가나다"), "channel", None::<String>, "user")
                .with_bot_id("🤖"),
        ];

        for key in cases {
            let encoded = key.storage_key();
            let parsed =
                SessionKey::from_storage_key(&encoded).expect("must parse canonical storage key");
            assert_eq!(
                parsed, key,
                "roundtrip must preserve all dimensions identically"
            );
            let from_str: SessionKey = encoded.parse().expect("FromStr must succeed");
            assert_eq!(from_str, key);
        }
    }

    #[test]
    fn storage_key_parser_rejects_malformed_inputs() {
        assert!(SessionKey::from_storage_key("").is_err());
        assert!(SessionKey::from_storage_key("not-a-key").is_err());
        assert!(SessionKey::from_storage_key("-|-|1:c|-|1:d").is_err()); // platform is None
        assert!(SessionKey::from_storage_key("7:discord|-|9:channel-2|-|6:user-3|extra").is_err());
        assert!(
            SessionKey::from_storage_key("7:discord|-|9:channel-2|-|6:user-3|2:42|trailing")
                .is_err()
        );
        assert!(SessionKey::from_storage_key("99:short|-|1:c|-|1:d").is_err()); // length out of range
    }
