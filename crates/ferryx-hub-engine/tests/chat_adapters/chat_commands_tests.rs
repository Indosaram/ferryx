    use ferryx_hub_engine::chat::commands::*;

    #[test]
    fn the_commands_parse_and_sessions_are_scoped() {
        assert_eq!(COMMANDS.len(), 22);
        assert_eq!(
            parse_command("/omo-rules", "").unwrap(),
            SlackCommand::Rules(ListAction::List)
        );
        assert_eq!(
            parse_command("/omo-rules", "close #2").unwrap(),
            SlackCommand::Rules(ListAction::Close(2))
        );
        assert!(parse_command("/omo-rules", "close 0").is_err());
        assert!(parse_command("/omo-rules", "retire 1").is_err());
        assert_eq!(
            parse_command("/omo-lessons", "pin 3").unwrap(),
            SlackCommand::Lessons(ListAction::Pin(3))
        );
        assert_eq!(
            parse_command("/omo-lessons", "retire 1").unwrap(),
            SlackCommand::Lessons(ListAction::Retire(1))
        );
        assert!(parse_command("/omo-lessons", "close 1").is_err());
        assert!(parse_command("/omo-model", "")
            .unwrap_err()
            .contains("Usage"));
        assert_eq!(
            parse_command("/omo-model", "opus").unwrap(),
            SlackCommand::Model("opus".into())
        );
        assert_eq!(parse_command("omo-stop", "").unwrap(), SlackCommand::Stop);
        assert_eq!(
            parse_command("/omo-yolo", "on").unwrap(),
            SlackCommand::Yolo(Some("on".into()))
        );
        let pair = parse_command("/omo-pair", "").unwrap_err();
        assert!(pair.contains("Usage"));
        assert!(matches!(
            parse_command("/omo-huddle", "join C1").unwrap(),
            SlackCommand::Huddle(HuddleAction::Join(_))
        ));
        assert!(parse_command("/omo-huddle", "join").is_err());
        let send = parse_command("/omo-sessions", "send pane --mode steer hello there").unwrap();
        assert_eq!(
            send,
            SlackCommand::Sessions(SessionsCommand::Send {
                target: "pane".into(),
                text: "hello there".into(),
                mode: "steer".into()
            })
        );
        assert_eq!(
            parse_command("/omo-unknown", "").unwrap(),
            SlackCommand::Help
        );
        let dm = SlashInvocation {
            command: "/omo-status".into(),
            text: String::new(),
            user_id: "U1".into(),
            channel_id: "D1".into(),
            team_id: "T1".into(),
            thread_ts: None,
        };
        let channel = SlashInvocation {
            channel_id: "C1".into(),
            ..dm.clone()
        };
        assert_eq!(session_key(&dm, "B1").user_id, "U1");
        assert!(session_key(&channel, "B1").user_id.is_empty());
        assert_eq!(session_key(&channel, "B1").bot_id.as_deref(), Some("B1"));
        let upload = upload_request("a.txt", "C1", Some("1.2"), "notes");
        assert_eq!(upload["method"], "files.upload");
        let messages = [
            ("1700.0001".to_owned(), "old".to_owned()),
            ("1700.0002".to_owned(), "new".to_owned()),
        ];
        let later = backfill("1700.0001", &messages);
        assert_eq!(later.len(), 1);
        assert!(lane_status_text("lane-a", "working").contains("working"));
    }
