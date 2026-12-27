    use ferryx_hub_engine::secretary::tools::*;
    use chrono::DateTime;
    use chrono::TimeDelta;
    use chrono_tz::Tz;
    use chrono::Utc;
    use serde_json::Value;
    use serde_json::json;
    use chrono::TimeZone as _;
    use sha2::Digest as _;

    fn seoul() -> Tz {
        chrono_tz::Asia::Seoul
    }

    fn now() -> DateTime<Utc> {
        unstamp("2026-12-10T00:00:00.000Z").unwrap()
    }

    #[test]
    fn every_action_and_tool_alias_is_recognised() {
        for action in [
            "remind",
            "supervisor_remind",
            "watch",
            "supervisor_watch",
            "schedule",
            "supervisor_schedule",
            "list_jobs",
            "cancel_job",
            "calendar_list",
            "calendar_propose_event",
            "calendar_decide",
        ] {
            assert!(is_action(action), "{action}");
        }
        assert!(!is_action("submit"));
        assert!(!is_action("calendar_delete"));
    }

    #[test]
    fn a_reminder_needs_exactly_one_time() {
        assert!(parse("remind", json!({"text": "call mom"})).is_err());
        assert!(parse(
            "remind",
            json!({"text": "x", "at": "2026-12-10 09:00", "inSeconds": 5})
        )
        .is_err());
        assert!(parse("remind", json!({"text": " ", "inSeconds": 5})).is_err());
        assert!(parse("remind", json!({"text": "x", "inSeconds": 0})).is_err());
        assert!(parse(
            "remind",
            json!({"text": "x", "inSeconds": 5, "channel": "C1"})
        )
        .is_err());
        let call = parse(
            "supervisor_remind",
            json!({"text": " call mom ", "inSeconds": 600}),
        )
        .unwrap();
        assert_eq!(
            call,
            SecretaryCall::Remind {
                text: "call mom".into(),
                at: None,
                in_seconds: Some(600)
            }
        );
    }

    #[test]
    fn a_local_reminder_time_is_read_in_the_owner_zone() {
        // 09:00 in Seoul is 00:00 UTC, exactly now: not in the future.
        let call = parse(
            "remind",
            json!({"text": "standup", "at": "2026-12-10 09:00"}),
        )
        .unwrap();
        assert!(plan(&call, "slack:C1/1.2", now(), seoul()).is_err());
        let call = parse(
            "remind",
            json!({"text": "standup", "at": "2026-12-10T09:30"}),
        )
        .unwrap();
        let job = plan(&call, "slack:C1/1.2", now(), seoul())
            .unwrap()
            .unwrap();
        assert_eq!(job.next_at, unstamp("2026-12-10T00:30:00Z").unwrap());
        assert_eq!(job.kind, JobKind::Remind);
        assert_eq!(job.spec["text"], "standup");
        assert!(job.job_id.starts_with("rem-"));
    }

    #[test]
    fn a_reminder_in_the_past_or_too_far_ahead_is_refused() {
        let past = parse("remind", json!({"text": "x", "at": "2026-12-09T23:59:00Z"})).unwrap();
        assert!(plan(&past, "m", now(), seoul()).is_err());
        let far = parse("remind", json!({"text": "x", "at": "2028-01-01T00:00:00Z"})).unwrap();
        assert!(plan(&far, "m", now(), seoul()).is_err());
        let garbage = parse("remind", json!({"text": "x", "at": "tomorrow morning"})).unwrap();
        assert!(plan(&garbage, "m", now(), seoul()).is_err());
    }

    #[test]
    fn a_replayed_request_names_the_same_job_and_another_message_another() {
        let call = parse("remind", json!({"text": "x", "inSeconds": 60})).unwrap();
        assert_eq!(call.job_id("m1"), call.job_id("m1"));
        assert_ne!(call.job_id("m1"), call.job_id("m2"));
        assert!(SecretaryCall::ListJobs {
            include_finished: false
        }
        .job_id("m1")
        .is_none());
    }

    #[test]
    fn watch_fields_of_another_kind_are_refused() {
        let error = parse(
            "watch",
            json!({"title": "t", "kind": "pr", "repo": "a/b", "number": 3, "url": "https://x"}),
        )
        .unwrap_err();
        assert!(
            error.message.contains("url does not apply"),
            "{}",
            error.message
        );
        assert!(parse("watch", json!({"title": "t", "kind": "weather"})).is_err());
        assert!(parse(
            "watch",
            json!({"title": "t", "kind": "pr", "repo": "nope", "number": 3})
        )
        .is_err());
        assert!(parse("watch", json!({"title": "t", "kind": "pr", "repo": "a/b"})).is_err());
        assert!(parse(
            "watch",
            json!({"title": "t", "kind": "pr", "repo": "a/b", "number": 3, "until": "approved"})
        )
        .is_err());
    }

    #[test]
    fn each_watch_kind_parses_with_its_defaults() {
        let pr = parse(
            "watch",
            json!({"title": "release PR", "kind": "pr", "repo": "Indosaram/ferryx", "number": 42}),
        )
        .unwrap();
        assert!(matches!(
            pr,
            SecretaryCall::Watch {
                condition: WatchCondition::Pr {
                    until: PrUntil::Merged,
                    number: 42,
                    ..
                },
                ..
            }
        ));
        let url = parse("watch", json!({"title": "site", "kind": "url", "url": "https://example.com/health", "status": 200})).unwrap();
        assert!(matches!(
            url,
            SecretaryCall::Watch {
                condition: WatchCondition::Url {
                    status: Some(200),
                    ..
                },
                ..
            }
        ));
        assert!(parse(
            "watch",
            json!({"title": "site", "kind": "url", "url": "ftp://example.com", "status": 200})
        )
        .is_err());
        assert!(parse(
            "watch",
            json!({"title": "site", "kind": "url", "url": "https://example.com"})
        )
        .is_err());
        assert!(parse(
            "watch",
            json!({"title": "f", "kind": "file", "path": "relative/file"})
        )
        .is_err());
        let command = parse(
            "watch",
            json!({"title": "c", "kind": "command", "argv": ["test", "-f", "/tmp/x"]}),
        )
        .unwrap();
        assert!(matches!(
            command,
            SecretaryCall::Watch {
                condition: WatchCondition::Command { exit_code: 0, .. },
                ..
            }
        ));
        assert!(parse(
            "watch",
            json!({"title": "c", "kind": "command", "argv": []})
        )
        .is_err());
        let mail = parse(
            "watch",
            json!({"title": "m", "kind": "mail", "from": "boss@example.com"}),
        )
        .unwrap();
        assert!(matches!(
            mail,
            SecretaryCall::Watch {
                condition: WatchCondition::Mail { .. },
                ..
            }
        ));
        let calendar = parse(
            "watch",
            json!({"title": "next meeting", "kind": "calendar"}),
        )
        .unwrap();
        assert!(matches!(
            calendar,
            SecretaryCall::Watch {
                condition: WatchCondition::Calendar {
                    within_minutes: 15,
                    ..
                },
                ..
            }
        ));
        assert!(parse(
            "watch",
            json!({"title": "x", "kind": "calendar", "everySeconds": 10})
        )
        .is_err());
        assert!(parse(
            "watch",
            json!({"title": "x", "kind": "calendar", "expiresInHours": 10000})
        )
        .is_err());
    }

    #[test]
    fn a_watch_looks_at_once_and_expires_by_default_after_a_week() {
        let call = parse(
            "watch",
            json!({"title": "m", "kind": "mail", "from": "a@b.c"}),
        )
        .unwrap();
        let job = plan(&call, "m", now(), seoul()).unwrap().unwrap();
        assert_eq!(job.next_at, now());
        assert_eq!(job.spec["everySeconds"], DEFAULT_POLL_SECS);
        assert_eq!(job.spec["expiresAt"], stamp(now() + TimeDelta::hours(168)));
        assert_eq!(job.spec["condition"]["kind"], "mail");
    }

    #[test]
    fn a_schedule_takes_the_owner_zone_and_refuses_a_tight_cron() {
        let call = parse(
            "schedule",
            json!({"title": "standup note", "cron": "0 9 * * 1-5", "post": "Standup in 5"}),
        )
        .unwrap();
        let job = plan(&call, "m", now(), seoul()).unwrap().unwrap();
        // Thursday 2026-12-10 09:00 KST = 00:00 UTC, which is not after now; next is Friday.
        assert_eq!(job.next_at, unstamp("2026-12-11T00:00:00Z").unwrap());
        assert_eq!(job.spec["timezone"], "Asia/Seoul");
        let tight = parse("schedule", json!({"title": "t", "cron": "*/10 * * * *", "goal": {"title": "g", "requirements": ["r | check: pr_merged acme/app#1"]}})).unwrap();
        assert!(plan(&tight, "m", now(), seoul()).is_err());
        let ok_post = parse(
            "schedule",
            json!({"title": "t", "cron": "*/10 * * * *", "post": "p"}),
        )
        .unwrap();
        assert!(plan(&ok_post, "m", now(), seoul()).is_ok());
        assert!(parse(
            "schedule",
            json!({"title": "t", "cron": "once:2026-12-10T00:00:00Z", "post": "p"})
        )
        .is_err());
        assert!(parse("schedule", json!({"title": "t", "cron": "0 9 * * *"})).is_err());
        assert!(parse("schedule", json!({"title": "t", "cron": "0 9 * * *", "post": "p", "goal": {"title": "g", "requirements": ["r"]}})).is_err());
        assert!(parse(
            "schedule",
            json!({"title": "t", "cron": "0 9 * * *", "goal": {"title": "g", "requirements": []}})
        )
        .is_err());
        // A requirement with no check Ferryx can run is refused when the job is scheduled.
        assert!(parse("schedule", json!({"title": "t", "cron": "0 9 * * *", "goal": {"title": "g", "requirements": ["r"]}})).is_err());
        let zone = parse(
            "schedule",
            json!({"title": "t", "cron": "0 9 * * *", "post": "p", "timezone": "Mars/Base"}),
        )
        .unwrap();
        assert!(plan(&zone, "m", now(), seoul()).is_err());
        let bad = parse(
            "schedule",
            json!({"title": "t", "cron": "61 9 * * *", "post": "p"}),
        )
        .unwrap();
        assert!(plan(&bad, "m", now(), seoul()).is_err());
    }

    #[test]
    fn a_calendar_proposal_is_validated_and_waits_for_the_owner() {
        let call = parse(
            "calendar_propose_event",
            json!({"title": "Dentist", "start": "2026-12-11 15:00", "end": "2026-12-11 16:00"}),
        )
        .unwrap();
        let job = plan(&call, "m", now(), seoul()).unwrap().unwrap();
        assert_eq!(job.state, "pending_approval");
        assert_eq!(job.kind, JobKind::CalendarProposal);
        assert_eq!(job.next_at, now() + PROPOSAL_TTL);
        assert_eq!(
            job.spec["draft"]["start"],
            json!(unstamp("2026-12-11T06:00:00Z").unwrap())
        );
        let backwards = parse(
            "calendar_propose_event",
            json!({"title": "x", "start": "2026-12-11 16:00", "end": "2026-12-11 15:00"}),
        )
        .unwrap();
        assert!(plan(&backwards, "m", now(), seoul()).is_err());
        let over = parse(
            "calendar_propose_event",
            json!({"title": "x", "start": "2026-12-01 10:00", "end": "2026-12-01 11:00"}),
        )
        .unwrap();
        assert!(plan(&over, "m", now(), seoul()).is_err());
    }

    #[test]
    fn list_cancel_calendar_and_decide_payloads_are_closed() {
        assert_eq!(
            parse("list_jobs", Value::Null).unwrap(),
            SecretaryCall::ListJobs {
                include_finished: false
            }
        );
        assert!(parse("cancel_job", json!({})).is_err());
        assert!(parse("calendar_list", json!({"days": 0})).is_err());
        assert!(parse("calendar_list", json!({"days": 40})).is_err());
        assert_eq!(
            parse("calendar_list", json!({"days": 2, "freeBusy": true})).unwrap(),
            SecretaryCall::CalendarList {
                from: None,
                days: Some(2),
                free_busy: true
            }
        );
        assert!(parse(
            "calendar_decide",
            json!({"proposalId": "cal-1", "decision": "maybe"})
        )
        .is_err());
        assert_eq!(
            parse(
                "calendar_decide",
                json!({"proposalId": "cal-1", "decision": "approve"})
            )
            .unwrap(),
            SecretaryCall::CalendarDecide {
                proposal_id: "cal-1".into(),
                approve: true
            }
        );
    }

    #[test]
    fn local_times_dates_and_offsets_are_read() {
        let tz = seoul();
        assert_eq!(
            parse_when("2026-12-10T09:00:00+09:00", tz),
            unstamp("2026-12-10T00:00:00Z")
        );
        assert_eq!(
            parse_when("2026-12-10 09:00", tz),
            unstamp("2026-12-10T00:00:00Z")
        );
        assert_eq!(
            parse_when("2026-12-10", tz),
            unstamp("2026-12-09T15:00:00Z")
        );
        assert_eq!(parse_when("next tuesday", tz), None);
        // A wall time inside a DST gap does not exist.
        assert_eq!(
            parse_when("2026-03-08 02:30", chrono_tz::America::New_York),
            None
        );
    }
