use super::*;
use crate::supervisor::questions::TurnEnded;

/// Rule 1: the project of the first @mentioned session's cwd on that session's host, and its
/// single host — even when the owner's message names no project at all.
#[tokio::test]
async fn a_mentioned_sessions_cwd_names_the_project_and_its_host() {
    let pool = many_project_pool().await;
    let projects = projects(&pool).await;
    let mention = SessionRef::new("host-a", "pty-1");
    let tools = tools_with_fleet(
        &pool,
        fleet_with(mention.clone(), "host-a", "/home/owner/code/other/src/deep"),
    );
    let turn = AppTurnGuard::begin_with_mentions(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-m1",
        WORK,
        vec![mention],
    );

    tools
        .handle(app(Some(turn.token()), submit()))
        .await
        .unwrap();

    let (project_id, host_id) = goal_target(&pool).await;
    assert_eq!(project_id, project_id_of(&projects, "other"));
    assert_eq!(host_id, "host-a");
}

/// Rule 1 wins over rule 2: the mentioned session's cwd decides even when the owner's text
/// names another project.
#[tokio::test]
async fn a_mentioned_session_outranks_a_project_name_in_the_message() {
    let pool = many_project_pool().await;
    let projects = projects(&pool).await;
    let mention = SessionRef::new("host-a", "pty-1");
    let tools = tools_with_fleet(
        &pool,
        fleet_with(mention.clone(), "host-a", "/home/owner/code/pane"),
    );
    let turn = AppTurnGuard::begin_with_mentions(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-m2",
        WORK,
        vec![mention],
    );

    tools
        .handle(app(Some(turn.token()), submit()))
        .await
        .unwrap();

    let (project_id, _) = goal_target(&pool).await;
    assert_eq!(project_id, project_id_of(&projects, "pane"));
}

/// Rule 2: a unique project name in the owner's message, whole-word and case-insensitive,
/// as in the plan's Korean example.
#[tokio::test]
async fn a_unique_project_name_in_the_owner_message_decides_the_project() {
    let pool = many_project_pool().await;
    let projects = projects(&pool).await;
    let tools = AppWorkTools::new(
        pool.clone(),
        crate::supervisor::SupervisorRuntime::of_test_thread(),
    );
    let turn = AppTurnGuard::begin(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-n1",
        "FERRYX에서 README 오타 고쳐줘",
    );

    tools
        .handle(app(Some(turn.token()), submit()))
        .await
        .unwrap();

    let (project_id, host_id) = goal_target(&pool).await;
    assert_eq!(project_id, project_id_of(&projects, "ferryx"));
    assert_eq!(host_id, "host-a");
}

/// The model's `project` hint resolves directly, though the message names no project.
#[tokio::test]
async fn a_submit_project_hint_resolves_without_a_question() {
    let pool = many_project_pool().await;
    let projects = projects(&pool).await;
    let tools = AppWorkTools::new(
        pool.clone(),
        crate::supervisor::SupervisorRuntime::of_test_thread(),
    );
    let turn = AppTurnGuard::begin(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-h1",
        WORK,
    );

    tools
        .handle(app(Some(turn.token()), submit_hinted("ferryx")))
        .await
        .unwrap();

    let (project_id, host_id) = goal_target(&pool).await;
    assert_eq!(project_id, project_id_of(&projects, "ferryx"));
    assert_eq!(host_id, "host-a");
}

/// A `project` hint naming no project is never guessed: the numbered question follows.
#[tokio::test]
async fn an_unknown_submit_project_hint_asks_the_numbered_question() {
    let pool = many_project_pool().await;
    let tools = AppWorkTools::new(
        pool.clone(),
        crate::supervisor::SupervisorRuntime::of_test_thread(),
    );
    let turn = AppTurnGuard::begin(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-h2",
        WORK,
    );

    let outcome = tools
        .handle(app(Some(turn.token()), submit_hinted("nope")))
        .await
        .unwrap();

    assert_eq!(outcome["outcome"], "needs_choice");
    assert_eq!(outcome["missing"], "project");
}

/// The `cwd` hint inside one project checkout resolves that project.
#[tokio::test]
async fn a_submit_cwd_hint_inside_a_checkout_resolves_the_project() {
    let pool = many_project_pool().await;
    let projects = projects(&pool).await;
    let tools = AppWorkTools::new(
        pool.clone(),
        crate::supervisor::SupervisorRuntime::of_test_thread(),
    );
    let turn = AppTurnGuard::begin(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-h3",
        WORK,
    );
    let call = match submit() {
        WorkToolCall::Submit {
            title,
            requirements,
            worker,
            project,
            ..
        } => WorkToolCall::Submit {
            title,
            requirements,
            worker,
            project,
            cwd: Some("/home/owner/code/pane/src".into()),
            checks: Vec::new(),
        },
        other => other,
    };

    tools.handle(app(Some(turn.token()), call)).await.unwrap();

    let (project_id, _) = goal_target(&pool).await;
    assert_eq!(project_id, project_id_of(&projects, "pane"));
}

/// The proposal title participates in the match, not only the owner's message.
#[tokio::test]
async fn the_proposal_title_also_names_the_project() {
    let pool = many_project_pool().await;
    let projects = projects(&pool).await;
    let tools = AppWorkTools::new(
        pool.clone(),
        crate::supervisor::SupervisorRuntime::of_test_thread(),
    );
    let turn = AppTurnGuard::begin(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-n2",
        WORK,
    );
    let titled = WorkToolCall::Submit {
        title: "Fix the typo in pane's README".into(),
        requirements: vec!["the typo is fixed | check: command [\"cargo\",\"test\"]".into()],
        worker: WorkerPreference::Any,
        project: None,
        cwd: None,
        checks: Vec::new(),
    };

    tools.handle(app(Some(turn.token()), titled)).await.unwrap();

    let (project_id, _) = goal_target(&pool).await;
    assert_eq!(project_id, project_id_of(&projects, "pane"));
}

/// Two projects named in one message are refused, never guessed: nothing is persisted and
/// admission holds the goal for the owner to pick.
#[tokio::test]
async fn two_matching_projects_are_refused_and_the_owner_picks() {
    let pool = many_project_pool().await;
    let tools = AppWorkTools::new(
        pool.clone(),
        crate::supervisor::SupervisorRuntime::of_test_thread(),
    );
    let turn = AppTurnGuard::begin(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-n3",
        "fix ferryx and pane",
    );

    let outcome = tools
        .handle(app(Some(turn.token()), submit()))
        .await
        .unwrap();

    assert_eq!(outcome["outcome"], "needs_choice");
    assert_eq!(outcome["missing"], "project");
    assert_eq!(goals(&pool).await, 0);
}

/// A project name that only occurs inside a longer word names nothing: with several
/// projects and no other hint, the owner still has to pick.
#[tokio::test]
async fn a_name_inside_another_word_names_no_project() {
    let pool = many_project_pool().await;
    let tools = AppWorkTools::new(
        pool.clone(),
        crate::supervisor::SupervisorRuntime::of_test_thread(),
    );
    let turn = AppTurnGuard::begin(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-n4",
        "fix the ferryxhub typo",
    );

    let outcome = tools
        .handle(app(Some(turn.token()), submit()))
        .await
        .unwrap();

    assert_eq!(outcome["outcome"], "needs_choice");
    assert_eq!(outcome["missing"], "project");
    assert_eq!(goals(&pool).await, 0);
}

/// A project on two hosts has no single host, so the host stays unresolved and admission
/// asks the owner instead of picking one.
#[tokio::test]
async fn a_project_on_two_hosts_names_no_host() {
    let pool = many_project_pool().await;
    let projects = projects(&pool).await;
    let ferryx = project_id_of(&projects, "ferryx").to_owned();
    bind_project_host(&pool, &ferryx, "host-b", "/srv/ferryx/.git")
        .await
        .unwrap();
    let tools = AppWorkTools::new(
        pool.clone(),
        crate::supervisor::SupervisorRuntime::of_test_thread(),
    );
    let turn = AppTurnGuard::begin(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-h1",
        "fix the ferryx README",
    );

    let outcome = tools
        .handle(app(Some(turn.token()), submit()))
        .await
        .unwrap();

    assert_eq!(outcome["outcome"], "needs_choice");
    assert_eq!(outcome["missing"], "host");
    assert_eq!(goals(&pool).await, 0);
}

/// Rule 4: a `needs_choice` for the project lists the project names, so the owner can answer
/// with one.
#[tokio::test]
async fn a_project_choice_lists_the_project_names() {
    let pool = many_project_pool().await;
    let tools = AppWorkTools::new(
        pool.clone(),
        crate::supervisor::SupervisorRuntime::of_test_thread(),
    );
    let turn = AppTurnGuard::begin(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-c1",
        "고쳐줘",
    );

    let outcome = tools
        .handle(app(Some(turn.token()), submit()))
        .await
        .unwrap();

    assert_eq!(outcome["outcome"], "needs_choice");
    assert_eq!(outcome["missing"], "project");
    let detail = outcome["detail"].as_str().unwrap();
    for name in ["ferryx", "other", "pane"] {
        assert!(detail.contains(name), "{detail} does not list {name}");
    }
    assert_eq!(goals(&pool).await, 0);
}

/// Rules 3 and 4 together, the plan's failure-then-success scenario: no name is asked for by
/// listing the names, and the next message naming exactly one project creates the goal.
#[tokio::test]
async fn the_project_named_in_answer_to_the_question_is_admitted() {
    let pool = many_project_pool().await;
    let projects = projects(&pool).await;
    let tools = AppWorkTools::new(
        pool.clone(),
        crate::supervisor::SupervisorRuntime::of_test_thread(),
    );

    let outcome = t21_submit(&tools, "req-c2", "고쳐줘").await;
    assert_eq!(outcome["missing"], "project");
    assert_eq!(goals(&pool).await, 0);

    let answer = AppTurnGuard::begin(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-c3",
        "ferryx",
    );
    let admitted = tools
        .handle(app(Some(answer.token()), submit()))
        .await
        .unwrap();
    assert_eq!(admitted["outcome"], "admitted");

    let (project_id, host_id) = goal_target(&pool).await;
    assert_eq!(project_id, project_id_of(&projects, "ferryx"));
    assert_eq!(host_id, "host-a");
    assert_eq!(goals(&pool).await, 1);
}

/// Rule 3 answers the supervisor's own question: the owner's message alone decides, so a
/// proposal title naming a second project cannot turn a one-name answer into a refusal.
#[tokio::test]
async fn an_answer_to_the_question_ignores_the_proposal_title() {
    let pool = many_project_pool().await;
    let projects = projects(&pool).await;
    let tools = AppWorkTools::new(
        pool.clone(),
        crate::supervisor::SupervisorRuntime::of_test_thread(),
    );
    t21_submit(&tools, "req-c4", "고쳐줘").await;

    let answer = AppTurnGuard::begin(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-c5",
        "ferryx",
    );
    let titled = WorkToolCall::Submit {
        title: "Fix the typo in pane's README".into(),
        requirements: vec!["the typo is fixed | check: command [\"cargo\",\"test\"]".into()],
        worker: WorkerPreference::Any,
        project: None,
        cwd: None,
        checks: Vec::new(),
    };

    tools
        .handle(app(Some(answer.token()), titled))
        .await
        .unwrap();

    let (project_id, _) = goal_target(&pool).await;
    assert_eq!(project_id, project_id_of(&projects, "ferryx"));
}

/// Rule 3 is conditional: without the earlier question, the same message and title name two
/// projects and are refused, never guessed.
#[tokio::test]
async fn without_a_question_the_same_title_still_names_two_projects() {
    let pool = many_project_pool().await;
    let tools = AppWorkTools::new(
        pool.clone(),
        crate::supervisor::SupervisorRuntime::of_test_thread(),
    );
    let turn = AppTurnGuard::begin(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-c6",
        "ferryx",
    );
    let titled = WorkToolCall::Submit {
        title: "Fix the typo in pane's README".into(),
        requirements: vec!["the typo is fixed | check: command [\"cargo\",\"test\"]".into()],
        worker: WorkerPreference::Any,
        project: None,
        cwd: None,
        checks: Vec::new(),
    };

    let outcome = tools.handle(app(Some(turn.token()), titled)).await.unwrap();

    assert_eq!(outcome["outcome"], "needs_choice");
    assert_eq!(outcome["missing"], "project");
    assert_eq!(goals(&pool).await, 0);
}

/// The question posted last takes the owner's number, whatever it asks for. The one before it takes
/// neither a number nor its option's name afterwards, only an answer that names it.
#[tokio::test]
async fn only_the_question_posted_last_takes_an_unnamed_answer() {
    use crate::supervisor::system_work::tests::{goal_targets, two_host_pool};
    let pool = two_host_pool().await;
    let tools = t21_tools(&pool);
    let host = t21_submit(&tools, "req-c7", "fix the ferryx README").await;
    assert_eq!(host["missing"], "host", "{host}");
    let project = t21_submit(&tools, "req-c8", "고쳐줘").await;
    assert_eq!(project["missing"], "project", "{project}");

    let answered = t21_submit(&tools, "req-c9", "2").await;
    assert_eq!(answered["outcome"], "admitted", "{answered}");
    let other = ("other".to_owned(), "host-a".to_owned());
    assert_eq!(goal_targets(&pool).await, [other.clone()]);
    for (request_id, text) in [("req-c10", "2"), ("req-c11", "host-b")] {
        let outcomes = say(&tools, &APP_TURNS, request_id, text, false).await;
        assert!(outcomes.is_empty(), "{text}: {outcomes:?}");
    }
    let (question_id, _) = newest_question(&pool, "host").await;
    let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
    let named =
        AppTurnGuard::begin_for_question(runtime.turns(), "req-c12", "host-b", &question_id);
    tools.finish_turn(&app_scope(), named.token()).await;
    let ferryx = ("ferryx".to_owned(), "host-b".to_owned());
    assert_eq!(goal_targets(&pool).await, [other, ferryx]);
}

/// A project named as `the X one` closes the question too, so a later number does not start the
/// same work again.
#[tokio::test]
async fn a_project_named_as_the_choice_leaves_no_question_for_a_later_number() {
    let pool = many_project_pool().await;
    let tools = t21_tools(&pool);
    t21_submit(&tools, "req-words1", "고쳐줘").await;
    let admitted = t21_submit(&tools, "req-words2", "the ferryx one please").await;
    assert_eq!(admitted["outcome"], "admitted", "{admitted}");
    assert_eq!(newest_question(&pool, "project").await.1, "answered");
    let later = t21_submit(&tools, "req-words3", "1").await;
    assert_eq!(later["outcome"], "needs_choice", "{later}");
    assert_eq!(goals(&pool).await, 1);
}

/// All of a message has to be an answer: a number in any form, an option's id or name, or the name
/// as the owner says it. The hub reads it whatever the model does.
#[tokio::test]
async fn a_whole_answer_in_any_form_picks_its_option() {
    for (text, name) in [
        ("2", "other"),
        ("2.", "other"),
        ("2번", "other"),
        ("#2", "other"),
        ("2번으로 해줘", "other"),
        ("2. other", "other"),
        ("ID", "other"),
        ("the ferryx one", "ferryx"),
        ("the ferryx one please", "ferryx"),
        ("ferryx로 해줘", "ferryx"),
        ("Pane으로", "pane"),
    ] {
        let pool = many_project_pool().await;
        let projects = projects(&pool).await;
        let expected = project_id_of(&projects, name);
        let tools = t21_tools(&pool);
        t21_submit(&tools, "req-form1", "고쳐줘").await;
        let text = if text == "ID" { expected } else { text };
        let outcomes = say(&tools, &APP_TURNS, "req-form2", text, false).await;
        assert!(
            matches!(outcomes.as_slice(), [SubmitOutcome::Admitted(_)]),
            "{text}: {outcomes:?}"
        );
        assert_eq!(goal_target(&pool).await.0, expected, "{text}");
    }
}

/// A new request that names a project, in the owner's words alone or also in the model's submit,
/// leaves an earlier question open: a reply to that one starts the work it held.
#[tokio::test]
async fn a_request_naming_a_project_leaves_an_earlier_question_open() {
    for call in [submit(), submit_hinted("ferryx")] {
        let pool = many_project_pool().await;
        let tools = t21_tools(&pool);
        t21_submit(&tools, "req-new1", "로그인 버그 고쳐줘").await;
        let (question_id, _) = newest_question(&pool, "project").await;

        let request = t21_turn("req-new2", "In ferryx, write the release notes");
        let admitted = tools.handle(app(Some(request.token()), call)).await;
        assert_eq!(admitted.unwrap()["outcome"], "admitted");
        drop(request);
        assert_eq!(newest_question(&pool, "project").await.1, "open");
        // A number that starts a sentence is no answer either.
        let sentence = say(&tools, &APP_TURNS, "req-new3", "2 more things later", false).await;
        assert!(sentence.is_empty(), "{sentence:?}");

        let turns = crate::supervisor::SupervisorRuntime::of_test_thread();
        let reply = AppTurnGuard::begin_for_question(turns.turns(), "req-new4", "2", &question_id);
        let admitted = tools.handle(app(Some(reply.token()), submit())).await;
        assert_eq!(admitted.unwrap()["outcome"], "admitted");
        assert_eq!(goals(&pool).await, 2);
    }
}

/// Words sent for an open question that pick no option are never refused: a status call answers,
/// and the project they name takes the work and closes the question.
#[tokio::test]
async fn words_for_an_open_question_are_a_hint_and_never_refused() {
    let pool = many_project_pool().await;
    let projects = projects(&pool).await;
    let tools = t21_tools(&pool);
    t21_submit(&tools, "req-hint1", "고쳐줘").await;
    let (question_id, _) = newest_question(&pool, "project").await;
    let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
    let words = "use other for this and keep it short";
    let turn = AppTurnGuard::begin_for_question(runtime.turns(), "req-hint2", words, &question_id);
    let status = WorkToolCall::Status { goal_id: None };
    tools.handle(app(Some(turn.token()), status)).await.unwrap();
    assert_eq!(newest_question(&pool, "project").await.1, "open");

    let admitted = tools
        .handle(app(Some(turn.token()), submit()))
        .await
        .unwrap();
    assert_eq!(admitted["outcome"], "admitted", "{admitted}");
    let (project_id, _) = goal_target(&pool).await;
    assert_eq!(project_id, project_id_of(&projects, "other"));
    let (newest, status) = newest_question(&pool, "project").await;
    assert_eq!((newest, status.as_str()), (question_id, "answered"));
}

/// Why a bare number is no answer to the question before it.
#[derive(Clone, Copy, Debug)]
enum Passed {
    /// The supervisor offered other choices since.
    OtherChoices,
    /// A newer question was asked and answered since.
    NewerAnswered,
}

/// A bare number answers only what was asked last, until the supervisor says something else, also
/// at the end of a turn that called no tool. A reply still answers it.
#[tokio::test]
async fn a_bare_number_answers_only_what_was_posted_last() {
    use crate::supervisor::transcript::{append, Role};

    use Passed::{NewerAnswered, OtherChoices};

    for passed in [OtherChoices, NewerAnswered] {
        for submits in [true, false] {
            let pool = many_project_pool().await;
            let tools = t21_tools(&pool);
            t21_submit(&tools, "req-late1", "고쳐줘").await;
            let (question_id, _) = newest_question(&pool, "project").await;
            let mut started = 0;
            match passed {
                OtherChoices => {
                    let text = "Should I 1) merge or 2) wait?";
                    append(&pool, Role::Supervisor, text, &[], "reply:req-late2", 1)
                        .await
                        .unwrap();
                }
                NewerAnswered => {
                    t21_submit(&tools, "req-late2", "문서도 고쳐줘").await;
                    t21_submit(&tools, "req-late3", "1").await;
                    started = 1;
                }
            }

            say(&tools, &APP_TURNS, "req-late4", "2", submits).await;
            assert_eq!(goals(&pool).await, started, "{passed:?} {submits}");
            let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
            let reply =
                AppTurnGuard::begin_for_question(runtime.turns(), "req-late5", "2", &question_id);
            tools.finish_turn(&app_scope(), reply.token()).await;
            assert_eq!(goals(&pool).await, started + 1, "{passed:?} {submits}");
        }
    }
}

/// However old a question is, a number answers it while the supervisor has posted nothing since.
#[tokio::test]
async fn an_old_question_takes_a_number_while_it_is_the_newest_post() {
    let pool = many_project_pool().await;
    let tools = t21_tools(&pool);
    t21_submit(&tools, "req-old1", "고쳐줘").await;
    sqlx::query("UPDATE supervisor_questions SET created_at = '2000-01-01T00:00:00+00:00'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE supervisor_app_transcript SET created_at = 1")
        .execute(&pool)
        .await
        .unwrap();
    say(&tools, &APP_TURNS, "req-old2", "2", false).await;
    assert_eq!(goals(&pool).await, 1);
}

/// A goal's report posted after the question takes the next number and option name away from it:
/// they answer nothing. The question still takes an answer that names it.
#[tokio::test]
async fn a_report_posted_after_a_question_takes_the_unnamed_answer() {
    let pool = many_project_pool().await;
    let tools = t21_tools(&pool);
    let running = t21_submit(&tools, "req-report1", "fix the pane README").await;
    let goal_id = running["receipt"]["goal_id"].as_str().unwrap().to_owned();
    t21_submit(&tools, "req-report2", "고쳐줘").await;
    let (question_id, _) = newest_question(&pool, "project").await;
    let report = "1. merged 2. released";
    let posted =
        crate::supervisor::goal_report::report_line(&pool, &goal_id, "report:q1", report).await;
    assert!(posted.unwrap());
    for (request_id, text) in [("req-report3", "2"), ("req-report4", "other")] {
        let outcomes = say(&tools, &APP_TURNS, request_id, text, false).await;
        assert!(outcomes.is_empty(), "{text}: {outcomes:?}");
    }
    assert_eq!(goals(&pool).await, 1);
    let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
    let named = AppTurnGuard::begin_for_question(runtime.turns(), "req-report5", "2", &question_id);
    tools.finish_turn(&app_scope(), named.token()).await;
    assert_eq!(goals(&pool).await, 2);
}

/// A number is read against what the owner saw when he sent it: a report posted between its
/// receipt and its turn does not take the question away, whichever app client sent it.
#[tokio::test]
async fn a_number_is_read_as_of_its_receipt() {
    use crate::supervisor::obligations::{open_owner_request, OwnerRequest};
    use crate::supervisor::transcript::{append, now_ms, Role};
    for adapter in ["desktop", "phone"] {
        let pool = many_project_pool().await;
        let tools = t21_tools(&pool);
        t21_submit(&tools, "req-queued1", "고쳐줘").await;
        sqlx::query("UPDATE supervisor_app_transcript SET created_at = 1")
            .execute(&pool)
            .await
            .unwrap();
        open_owner_request(
            &pool,
            &OwnerRequest {
                adapter,
                conversation_id: APP_CHANNEL,
                source_message_id: "req-queued2",
                channel_id: None,
                thread_id: None,
                text: "2",
                resume: None,
            },
        )
        .await
        .unwrap();
        sqlx::query("UPDATE owner_answer_obligations SET admitted_at = '2020-01-01T00:00:00Z'")
            .execute(&pool)
            .await
            .unwrap();
        let report = "Goal is done.";
        append(&pool, Role::Supervisor, report, &[], "report:q2", now_ms())
            .await
            .unwrap();
        say(&tools, &APP_TURNS, "req-queued2", "2", false).await;
        assert_eq!(goals(&pool).await, 1, "{adapter}");
    }
}

/// An app turn that fails after its core started work answers with that work, not with a failure
/// that asks the owner to send the message again.
#[tokio::test]
async fn a_failed_app_turn_names_the_work_it_started() {
    use crate::supervisor::fake_core_host;
    use crate::supervisor::transcript::{converse, Converse, ConverseInput, CoreAppTurn, Flights};
    let pool = owner_pool().await;
    let (core, host, _data) = fake_core_host::core(&pool).await;
    host.hold("README");
    let input = ConverseInput {
        text: "fix the README".into(),
        mentions: Vec::new(),
        request_id: "req-broken1".into(),
        question_id: None,
    };
    let engine = CoreAppTurn {
        core,
        pool: pool.clone(),
        input: input.clone(),
    };
    let flights = Flights::default();
    let ctx = Converse {
        pool: &pool,
        engine: &engine,
        adapter: ChannelProvider::PHONE,
        rules: None,
        flights: &flights,
        now: &|| 7_i64,
        changed: &|| {},
        learning: None,
    };
    let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
    let tools = t21_tools(&pool);
    let breaks = async {
        host.asked().await;
        let turn = runtime.turns().only_live();
        let submitted = tools.handle(app(Some(turn), submit())).await.unwrap();
        host.fail_held();
        submitted["receipt"]["goal_id"].as_str().unwrap().to_owned()
    };
    let (done, goal_id) = tokio::join!(converse(&ctx, &input), breaks);
    let done = done.unwrap();
    assert!(done["reply"].to_string().contains(&goal_id), "{done}");
    let open: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM owner_answer_obligations WHERE answered_at IS NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(open, 0, "it does not run again");
}

/// A turn that asked the owner something and is run again asks anew: the core does not return the
/// reply that showed the question its first run took back.
#[tokio::test]
async fn a_turn_that_asked_runs_again_in_full() {
    use crate::supervisor::core_agent::{SupervisorCore, TurnRequest};
    let pool = many_project_pool().await;
    let (core, host, _data) = crate::supervisor::fake_core_host::core(&pool).await;
    host.hold("고쳐줘");
    let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
    let tools = t21_tools(&pool);
    let request = || TurnRequest {
        request_id: Some("req-twice1".into()),
        ..TurnRequest::new("고쳐줘")
    };
    let scope = app_scope();
    let first = AppTurnGuard::begin(runtime.turns(), "req-twice1", "고쳐줘");
    let asks = async {
        host.asked().await;
        let asked = tools.handle(app(Some(first.token()), submit())).await;
        assert_eq!(asked.unwrap()["missing"], "project");
        host.finish_held("Which project?");
    };
    let (reply, ()) = tokio::join!(core.turn(&scope, first.token(), request()), asks);
    assert!(reply.unwrap().text.contains("Which project?"));
    drop(first);
    let again = AppTurnGuard::begin(runtime.turns(), "req-twice1", "고쳐줘");
    core.turn(&scope, again.token(), request()).await.unwrap();
    assert_eq!(host.messages().len(), 2);
}

/// A later reply that shows the question again, by its id, keeps it the one a number answers. One
/// that only lists the same projects does not.
#[tokio::test]
async fn a_question_shown_again_still_takes_a_number() {
    use crate::supervisor::transcript::{append, Role};
    for (names_it, started) in [(true, 1), (false, 0)] {
        let pool = many_project_pool().await;
        let tools = t21_tools(&pool);
        t21_submit(&tools, "req-shown1", "고쳐줘").await;
        let question: String = sqlx::query_scalar("SELECT question_id FROM supervisor_questions")
            .fetch_one(&pool)
            .await
            .unwrap();
        let named = if names_it { question.as_str() } else { "" };
        let again = format!("Still open: {named}\n1. ferryx\n2. other\n3. pane");
        for (request, text) in [
            ("reply:req-shown2", "All quiet."),
            ("reply:req-shown3", again.as_str()),
        ] {
            append(&pool, Role::Supervisor, text, &[], request, 1)
                .await
                .unwrap();
        }
        say(&tools, &APP_TURNS, "req-shown4", "2", false).await;
        assert_eq!(goals(&pool).await, started, "{again}");
    }
}

/// An answer refused after the model wrote its reply is named in that reply.
#[tokio::test]
async fn a_refusal_at_the_end_of_a_turn_is_shown() {
    let pool = many_project_pool().await;
    let tools = t21_tools(&pool);
    t21_submit(&tools, "req-late-no1", "고쳐줘").await;
    sqlx::query(
        "CREATE TRIGGER refuse_goals BEFORE INSERT ON supervisor_goals
         BEGIN SELECT RAISE(ABORT, 'refused'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let turn = t21_turn("req-late-no2", "1");
    tools.finish_turn(&app_scope(), turn.token()).await;
    let record = turn.record();
    let rejected = &record.rejected;
    assert_eq!(rejected.len(), 1, "{rejected:?}");
    let shown = crate::chat::owner_reply::render_reply("Noted.", &record);
    assert!(shown.contains(&rejected[0]), "{shown}");
}

/// One owner message of the app conversation, for the todo 21 tests.
fn t21_turn(request_id: &str, text: &str) -> AppTurnGuard {
    let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
    AppTurnGuard::begin(runtime.turns(), request_id, text)
}

fn t21_tools(pool: &SqlitePool) -> AppWorkTools {
    let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
    AppWorkTools::new(pool.clone(), runtime)
}

/// The model's submit in the turn of `request_id` answering `text`, whose reply the owner got.
async fn t21_submit(tools: &AppWorkTools, request_id: &str, text: &str) -> Value {
    let turn = t21_turn(request_id, text);
    let outcome = tools
        .handle(app(Some(turn.token()), submit()))
        .await
        .unwrap();
    drop(turn);
    settle(&tools.pool, &APP_TURNS, request_id, TurnEnded::Completed).await;
    outcome
}

/// Todo 21: a reply to the project question with a typo of exactly one project's name
/// (`feryx`) answers it; the hub read the typo, so the reply names the project. An everyday
/// reply (`done`, one edit from no name here but close to short ones) is never a typo.
#[tokio::test]
async fn a_typo_of_one_project_name_answers_the_question() {
    let pool = many_project_pool().await;
    let projects = projects(&pool).await;
    let tools = t21_tools(&pool);
    let outcome = t21_submit(&tools, "req-t21-1", "고쳐줘").await;
    assert_eq!(outcome["missing"], "project");

    let admitted = t21_submit(&tools, "req-t21-2", "feryx").await;
    assert_eq!(admitted["outcome"], "admitted", "{admitted}");
    let (project_id, _) = goal_target(&pool).await;
    assert_eq!(project_id, project_id_of(&projects, "ferryx"));
    let acknowledgment = admitted["acknowledgment"].as_str().unwrap();
    assert!(
        acknowledgment.starts_with("프로젝트: ferryx로 진행\n"),
        "{acknowledgment}"
    );
    use crate::supervisor::questions::names_closely;
    for reply in ["done", "fine", "yes", "ok"] {
        assert!(!names_closely(reply, "pane"), "{reply}");
        assert!(!names_closely(reply, "dome"), "{reply}");
    }
    // A four-letter name takes one typo only.
    assert!(!names_closely("pnae", "pane"));
    assert!(names_closely("panes", "pane"));
}

/// Todo 21: a bare option number answers the open project question with that option, and the
/// question is answered.
#[tokio::test]
async fn an_option_number_answers_the_question_with_that_option() {
    let pool = many_project_pool().await;
    let projects = projects(&pool).await;
    let tools = t21_tools(&pool);
    let outcome = t21_submit(&tools, "req-t21-3", "고쳐줘").await;
    assert_eq!(outcome["missing"], "project");
    let detail = outcome["detail"].as_str().unwrap();
    assert!(detail.contains("2. other"), "{detail}");

    let admitted = t21_submit(&tools, "req-t21-4", "2").await;
    assert_eq!(admitted["outcome"], "admitted", "{admitted}");
    let (project_id, _) = goal_target(&pool).await;
    assert_eq!(project_id, project_id_of(&projects, "other"));
    let open: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM supervisor_questions WHERE missing = 'project' AND status = 'open'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(open, 0, "the number answered the question");
}

/// Todo 21: a reply naming two projects is refused and asked again with numbered options.
#[tokio::test]
async fn an_ambiguous_reply_is_asked_again_with_numbered_options() {
    let pool = many_project_pool().await;
    let tools = t21_tools(&pool);
    t21_submit(&tools, "req-t21-5", "고쳐줘").await;

    let outcome = t21_submit(&tools, "req-t21-6", "ferryx pane").await;
    assert_eq!(outcome["outcome"], "needs_choice", "{outcome}");
    assert_eq!(outcome["missing"], "project");
    let detail = outcome["detail"].as_str().unwrap();
    assert!(
        detail.contains("1. ferryx") && detail.contains("2. pane"),
        "{detail}"
    );
    assert_eq!(goals(&pool).await, 0);
}

/// Todo 21: while a question is pending, a reply that contains exactly one project name of four
/// or more characters inside a longer word resolves it, and the reply names the chosen project.
#[tokio::test]
async fn a_pending_answer_containing_one_name_is_inferred_and_announced() {
    let pool = many_project_pool().await;
    let projects = projects(&pool).await;
    let tools = t21_tools(&pool);
    t21_submit(&tools, "req-t21-7", "고쳐줘").await;

    let admitted = t21_submit(&tools, "req-t21-8", "ferryxhub").await;
    assert_eq!(admitted["outcome"], "admitted", "{admitted}");
    let (project_id, _) = goal_target(&pool).await;
    assert_eq!(project_id, project_id_of(&projects, "ferryx"));
    let acknowledgment = admitted["acknowledgment"].as_str().unwrap();
    assert!(
        acknowledgment.starts_with("프로젝트: ferryx로 진행\n"),
        "{acknowledgment}"
    );
}

/// Todo 21: a thread whose lane belongs to a goal names that goal's project, without asking;
/// another thread names none.
#[tokio::test]
async fn a_thread_bound_to_a_lane_names_its_project() {
    let pool = many_project_pool().await;
    let projects = projects(&pool).await;
    let tools = t21_tools(&pool);
    t21_submit(&tools, "req-t21-9", "fix the pane README").await;
    let lane_key: String = sqlx::query_scalar("SELECT lane_key FROM supervisor_goals")
        .fetch_one(&pool)
        .await
        .unwrap();
    let thread = crate::lanes::threads::thread_ref("D1", "1700.000001");
    crate::lanes::threads::remember_thread_ref(&pool, &lane_key, &thread)
        .await
        .unwrap();
    let supervisor_id = crate::supervisor::identity_of(&pool, OWNER)
        .await
        .unwrap()
        .unwrap()
        .supervisor_id;

    let bound = TurnContext {
        thread: Some(("D1", "1700.000001")),
        ..TurnContext::default()
    };
    let resolved = resolve_project(&pool, &supervisor_id, "고쳐줘", "", &bound)
        .await
        .unwrap()
        .expect("the thread names the project");
    assert_eq!(resolved.project_id, project_id_of(&projects, "pane"));
    assert!(resolved.inferred);

    let other = TurnContext {
        thread: Some(("D1", "1800.000001")),
        ..TurnContext::default()
    };
    let unbound = resolve_project(&pool, &supervisor_id, "고쳐줘", "", &other)
        .await
        .unwrap();
    assert_eq!(unbound, None);
}

/// Todo 21: with one registered project, a request naming none goes to it and the reply says
/// so; a destructive or external request asks the owner to confirm it first, and his number
/// admits it.
#[tokio::test]
async fn the_only_project_is_announced_and_confirmed_before_a_destructive_request() {
    let pool = owner_pool().await;
    let tools = t21_tools(&pool);
    let admitted = t21_submit(&tools, "req-t21-10", WORK).await;
    let acknowledgment = admitted["acknowledgment"].as_str().unwrap();
    assert!(
        acknowledgment.starts_with("프로젝트: ferryx로 진행\n"),
        "{acknowledgment}"
    );
    assert_eq!(goals(&pool).await, 1);

    let outcome = t21_submit(&tools, "req-t21-11", "npm publish 해줘").await;
    assert_eq!(outcome["outcome"], "needs_choice", "{outcome}");
    assert_eq!(outcome["missing"], "project");
    let detail = outcome["detail"].as_str().unwrap();
    assert!(
        detail.contains("publish") && detail.contains("1. ferryx"),
        "{detail}"
    );
    assert_eq!(goals(&pool).await, 1, "nothing ran before confirming");

    let confirmed = t21_submit(&tools, "req-t21-12", "1").await;
    let state = confirmed["outcome"].as_str().unwrap_or_default();
    assert!(["admitted", "awaiting_owner"].contains(&state), "{state}");
    assert_eq!(goals(&pool).await, 2);
}

/// Todo 21 (verify attempt 2): with several projects, a destructive request on a project
/// inferred from part of the answer lists that project as option 1, recommended, and `네`
/// confirms it.
#[tokio::test]
async fn a_destructive_request_confirms_the_inferred_project_as_option_one() {
    let pool = many_project_pool().await;
    let projects = projects(&pool).await;
    let tools = t21_tools(&pool);
    t21_submit(&tools, "req-t21-20", "고쳐줘").await;

    let outcome = t21_submit(&tools, "req-t21-21", "npm publish panehub").await;
    assert_eq!(outcome["outcome"], "needs_choice", "{outcome}");
    let detail = outcome["detail"].as_str().unwrap();
    assert!(detail.contains("1. pane"), "{detail}");
    assert!(detail.contains("(recommended)"), "{detail}");
    assert_eq!(goals(&pool).await, 0);

    let confirmed = t21_submit(&tools, "req-t21-22", "네").await;
    assert_eq!(confirmed["outcome"], "admitted", "{confirmed}");
    let (project_id, _) = goal_target(&pool).await;
    assert_eq!(project_id, project_id_of(&projects, "pane"));
}

/// Todo 21 (verify attempt 2): a mentioned session decides the project, so a number in the
/// same message does not answer (and close) the pending question.
#[tokio::test]
async fn a_mention_leaves_the_pending_question_open() {
    let pool = many_project_pool().await;
    let mention = SessionRef::new("host-a", "pty-1");
    let tools = tools_with_fleet(
        &pool,
        fleet_with(mention.clone(), "host-a", "/home/owner/code/other"),
    );
    t21_submit(&tools, "req-t21-23", "고쳐줘").await;

    let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
    let turn = AppTurnGuard::begin_with_mentions(runtime.turns(), "req-t21-m", "2", vec![mention]);
    tools
        .handle(app(Some(turn.token()), submit()))
        .await
        .unwrap();
    let open: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM supervisor_questions WHERE missing = 'project' AND status = 'open'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(open, 1, "the mention outranked the number");
}

#[tokio::test]
async fn router_keeps_app_calls_with_the_app_handler() {
    use crate::supervisor::work_router::{WorkScopeKind, WorkToolRouter};

    let pool = owner_pool().await;
    let other = Arc::new(OtherScope::default());
    let mut tools = WorkToolRouter::default();
    tools.register(
        WorkScopeKind::App,
        Arc::new(AppWorkTools::new(
            pool,
            crate::supervisor::SupervisorRuntime::of_test_thread(),
        )),
    );
    tools.register(WorkScopeKind::Chat, other.clone());
    let slack = ConversationScope {
        project_id: None,
        channel_key: "slack:T1:UBOT:D1:".into(),
    };
    let reply = tools
        .handle(request(slack, Some(1), WorkToolCall::ListSessions))
        .await
        .unwrap();
    assert_eq!(reply["handledBy"], "slack");
    assert_eq!(other.calls.load(Ordering::SeqCst), 1);
    let turn = AppTurnGuard::begin(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-8",
        WORK,
    );
    let refused = tools
        .handle(app(Some(turn.token()), WorkToolCall::ListSessions))
        .await
        .unwrap_err();
    assert_eq!(refused.code, "SUPERVISOR_SESSIONS_UNAVAILABLE");
    assert_eq!(other.calls.load(Ordering::SeqCst), 1);
}

/// Rule 1: Authenticated owner choice beats conflicting model proposal hint.
#[tokio::test]
async fn binding_beats_conflicting_model_hint() {
    let pool = many_project_pool().await;
    let projects = projects(&pool).await;
    let turn = AppTurnGuard::begin(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-bind-1",
        WORK,
    );
    let pane_id = project_id_of(&projects, "pane").to_owned();

    let actor = ActorContext {
        principal: OWNER.into(),
        source_adapter: ChannelProvider::DESKTOP,
        source_message_id: format!("app:{}", turn.token()),
        source_body: WORK.into(),
        original_body: None,
        channel_binding_id: None,
        choices: OwnerChoices {
            project_id: Some(pane_id.clone()),
            ..OwnerChoices::default()
        },
    };
    let mut work = submit_from_call(
        "Work on ferryx",
        &[r#"done | check: command ["cargo","test"]"#.into()],
        &[],
        WorkerPreference::Any,
        &actor,
    )
    .unwrap();
    work.project_id = Some(project_id_of(&projects, "ferryx").to_owned());

    let (resolved, inferred, answers) = resolve_for_turn(
        &pool,
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        &APP_TURNS,
        OWNER,
        &actor,
        &work,
        Some(turn.token()),
        None,
        &questions::Conversation::channel(ChannelProvider::DESKTOP, APP_CHANNEL),
    )
    .await
    .unwrap();

    assert_eq!(resolved.project_id.as_deref(), Some(pane_id.as_str()));
    assert_eq!(resolved.host_id.as_deref(), Some("host-a"));
    assert!(!inferred, "the owner's binding chose the project");
    assert_eq!(answers, None);
}

/// Symlink-escaping session cwd is ignored and does not attribute to the project.
#[tokio::test]
async fn symlink_escaping_session_cwd_is_ignored() {
    let pool = many_project_pool().await;
    let mention = SessionRef::new("host-a", "pty-sym");
    let tools = tools_with_fleet(
        &pool,
        fleet_with(mention.clone(), "host-a", "/tmp/escaped_outside"),
    );
    let turn = AppTurnGuard::begin_with_mentions(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-sym1",
        "fix bug",
        vec![mention],
    );

    let outcome = tools
        .handle(app(Some(turn.token()), submit()))
        .await
        .unwrap();

    assert_eq!(outcome["outcome"], "needs_choice");
    assert_eq!(outcome["missing"], "project");
    assert_eq!(goals(&pool).await, 0);
}

/// Symlink-escaping cwd hint in submit is ignored.
#[tokio::test]
async fn symlink_escaping_cwd_hint_is_ignored() {
    let pool = many_project_pool().await;
    let projects = projects(&pool).await;
    let ferryx_id = project_id_of(&projects, "ferryx");
    let validated = validate_cwd_hint(&pool, ferryx_id, "/etc/passwd").await;
    assert_eq!(validated, None);
}

/// Multiple hosts for a project asks the owner for host, and answering via question_id admits.
#[tokio::test]
async fn multiple_hosts_asked_and_answered_by_explicit_question_id() {
    let pool = many_project_pool().await;
    let projects = projects(&pool).await;
    let ferryx = project_id_of(&projects, "ferryx").to_owned();
    bind_project_host(&pool, &ferryx, "host-b", "/srv/ferryx/.git")
        .await
        .unwrap();
    let tools = AppWorkTools::new(
        pool.clone(),
        crate::supervisor::SupervisorRuntime::of_test_thread(),
    );

    let asked = AppTurnGuard::begin(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-mh1",
        "fix the ferryx README",
    );
    let outcome = tools
        .handle(app(Some(asked.token()), submit()))
        .await
        .unwrap();
    assert_eq!(outcome["outcome"], "needs_choice");
    assert_eq!(outcome["missing"], "host");
    assert_eq!(goals(&pool).await, 0);

    let question_id: String = sqlx::query_scalar(
        "SELECT question_id FROM supervisor_questions WHERE owner_principal = ? AND missing = 'host' AND status = 'open'",
    )
    .bind(OWNER)
    .fetch_one(&pool)
    .await
    .unwrap();

    let answer = AppTurnGuard::begin_for_question(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-mh2",
        "host-b",
        &question_id,
    );
    let admitted = tools
        .handle(app(Some(answer.token()), submit()))
        .await
        .unwrap();
    assert_eq!(admitted["outcome"], "admitted");
    let (project_id, host_id) = goal_target(&pool).await;
    assert_eq!(project_id, ferryx);
    assert_eq!(host_id, "host-b");
    assert_eq!(goals(&pool).await, 1);
}

/// An answer to an explicit question id that is done is refused. A number none of an open
/// question's options has is ordinary text.
#[tokio::test]
async fn explicit_question_id_refuses_only_an_answer_to_a_done_question() {
    let pool = many_project_pool().await;
    let tools = AppWorkTools::new(
        pool.clone(),
        crate::supervisor::SupervisorRuntime::of_test_thread(),
    );

    let asked = AppTurnGuard::begin(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-stale1",
        "고쳐줘",
    );
    let outcome = tools
        .handle(app(Some(asked.token()), submit()))
        .await
        .unwrap();
    assert_eq!(outcome["missing"], "project");

    let question_id: String = sqlx::query_scalar(
        "SELECT question_id FROM supervisor_questions WHERE owner_principal = ? AND missing = 'project' AND status = 'open'",
    )
    .bind(OWNER)
    .fetch_one(&pool)
    .await
    .unwrap();

    // Out of bounds option 99: the model's submit asks again.
    let invalid_turn = AppTurnGuard::begin_for_question(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-stale2",
        "99",
        &question_id,
    );
    let again = tools
        .handle(app(Some(invalid_turn.token()), submit()))
        .await
        .unwrap();
    assert_eq!(again["missing"], "project", "{again}");
    assert_eq!(goals(&pool).await, 0);

    // Valid answer succeeds.
    let valid_turn = AppTurnGuard::begin_for_question(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-stale3",
        "1",
        &question_id,
    );
    let ok = tools
        .handle(app(Some(valid_turn.token()), submit()))
        .await
        .unwrap();
    assert_eq!(ok["outcome"], "admitted");

    // Now answering the same question again is stale.
    let stale_turn = AppTurnGuard::begin_for_question(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-stale4",
        "1",
        &question_id,
    );
    let err = tools
        .handle(app(Some(stale_turn.token()), submit()))
        .await
        .unwrap_err();
    assert_eq!(err.code, "SUPERVISOR_QUESTION_INVALID");
}

/// A turn that answered its question and was cut off before its reply was stored runs again with
/// the same request id: it gets the goal it admitted, not a stale-answer refusal.
#[tokio::test]
async fn a_question_answer_run_again_returns_the_goal_it_admitted() {
    let pool = many_project_pool().await;
    let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
    let tools = AppWorkTools::new(pool.clone(), runtime.clone());

    let asked = AppTurnGuard::begin(runtime.turns(), "req-again1", "고쳐줘");
    let outcome = tools
        .handle(app(Some(asked.token()), submit()))
        .await
        .unwrap();
    assert_eq!(outcome["missing"], "project");
    let question_id: String = sqlx::query_scalar(
        "SELECT question_id FROM supervisor_questions WHERE owner_principal = ? AND status = 'open'",
    )
    .bind(OWNER)
    .fetch_one(&pool)
    .await
    .unwrap();

    let first = AppTurnGuard::begin_for_question(runtime.turns(), "req-again2", "1", &question_id);
    let admitted = tools
        .handle(app(Some(first.token()), submit()))
        .await
        .unwrap();
    drop(first);
    assert_eq!(admitted["outcome"], "admitted");
    let goal: String = sqlx::query_scalar("SELECT goal_id FROM supervisor_goals")
        .fetch_one(&pool)
        .await
        .unwrap();

    let again = AppTurnGuard::begin_for_question(runtime.turns(), "req-again2", "1", &question_id);
    let replayed = tools
        .handle(app(Some(again.token()), submit()))
        .await
        .unwrap();
    assert_eq!(replayed["outcome"], "admitted");
    assert!(replayed.to_string().contains(&goal), "{replayed}");
    assert_eq!(goals(&pool).await, 1);
}

/// A turn cut off after it marked its question answered and before it admitted the goal finishes
/// that answer when it runs again, once, also when the channel no longer finds an open question
/// for it. Another message, or the same id with another answer, stays refused.
#[tokio::test]
async fn a_question_answer_cut_off_before_admission_is_finished_once() {
    let pool = many_project_pool().await;
    let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
    let tools = AppWorkTools::new(pool.clone(), runtime.clone());

    let asked = AppTurnGuard::begin(runtime.turns(), "req-cut1", "고쳐줘");
    let outcome = tools
        .handle(app(Some(asked.token()), submit()))
        .await
        .unwrap();
    assert_eq!(outcome["missing"], "project");
    let question_id: String = sqlx::query_scalar(
        "SELECT question_id FROM supervisor_questions WHERE owner_principal = ? AND status = 'open'",
    )
    .bind(OWNER)
    .fetch_one(&pool)
    .await
    .unwrap();

    // The first run got as far as marking the question answered.
    let actor = APP_TURNS.actor(OWNER, "req-cut2", "1");
    let answered = crate::supervisor::questions::answer_question(&pool, &actor, &question_id, "1")
        .await
        .unwrap()
        .expect("option 1 answers the question");
    assert_eq!(goals(&pool).await, 0);

    for (request_id, answer) in [("req-cut3", "1"), ("req-cut2", "2")] {
        let other =
            AppTurnGuard::begin_for_question(runtime.turns(), request_id, answer, &question_id);
        let refused = tools
            .handle(app(Some(other.token()), submit()))
            .await
            .unwrap_err();
        assert_eq!(refused.code, "SUPERVISOR_QUESTION_INVALID", "{request_id}");
        assert_eq!(goals(&pool).await, 0);
    }

    for _ in 0..2 {
        let again = AppTurnGuard::begin(runtime.turns(), "req-cut2", "1");
        let admitted = tools
            .handle(app(Some(again.token()), submit()))
            .await
            .unwrap();
        assert_eq!(admitted["outcome"], "admitted", "{admitted}");
        assert_eq!(goals(&pool).await, 1);
    }
    assert_eq!(goal_target(&pool).await.0, answered.selected);
}

/// A stop that lands after the answer is marked and before its goal is admitted opens the question
/// again: that answer starts no goal, and the owner's next one starts it once. The message answers
/// the question by its id or with a bare number the submit reads.
#[tokio::test]
async fn a_stop_between_a_question_answer_and_its_admission_starts_no_goal() {
    for by_id in [true, false] {
        let pool = many_project_pool().await;
        let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
        let tools = AppWorkTools::new(pool.clone(), runtime.clone());
        t21_submit(&tools, "req-stop1", "고쳐줘").await;
        let question_id: String = sqlx::query_scalar(
            "SELECT question_id FROM supervisor_questions
              WHERE owner_principal = ? AND status = 'open'",
        )
        .bind(OWNER)
        .fetch_one(&pool)
        .await
        .unwrap();
        // The stop's write follows the mark at once.
        sqlx::query(
            "CREATE TRIGGER stop_after_answer AFTER UPDATE ON supervisor_questions
             WHEN NEW.status = 'answered'
             BEGIN
                 UPDATE supervisor_questions SET status = 'open', answered_at = NULL,
                        answered_by = NULL, answered_body = NULL, answered_option = NULL
                  WHERE question_id = NEW.question_id;
             END",
        )
        .execute(&pool)
        .await
        .unwrap();

        let stopped = if by_id {
            AppTurnGuard::begin_for_question(runtime.turns(), "req-stop2", "1", &question_id)
        } else {
            AppTurnGuard::begin(runtime.turns(), "req-stop2", "1")
        };
        let refused = tools
            .handle(app(Some(stopped.token()), submit()))
            .await
            .unwrap_err();
        assert_eq!(refused.code, "SUPERVISOR_WORK_STALE", "by id: {by_id}");
        assert_eq!(goals(&pool).await, 0);
        drop(stopped);
        let status: String =
            sqlx::query_scalar("SELECT status FROM supervisor_questions WHERE question_id = ?")
                .bind(&question_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, "open");

        sqlx::query("DROP TRIGGER stop_after_answer")
            .execute(&pool)
            .await
            .unwrap();
        let next =
            AppTurnGuard::begin_for_question(runtime.turns(), "req-stop3", "1", &question_id);
        let admitted = tools
            .handle(app(Some(next.token()), submit()))
            .await
            .unwrap();
        assert_eq!(admitted["outcome"], "admitted", "{admitted}");
        assert_eq!(goals(&pool).await, 1);
    }
}

/// The id and status of the newest question the hub asked for `missing`.
async fn newest_question(pool: &SqlitePool, missing: &str) -> (String, String) {
    sqlx::query_as(
        "SELECT question_id, status FROM supervisor_questions WHERE missing = ?
          ORDER BY rowid DESC LIMIT 1",
    )
    .bind(missing)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Stores the reply of the turn of `request_id` in `channel`: the questions it asked, else a word.
async fn store_reply(pool: &SqlitePool, channel: &OwnerChannel, request_id: &str) {
    use crate::supervisor::transcript::{append, now_ms, Role};
    let asked: Vec<String> = sqlx::query_scalar(
        "SELECT question_id FROM supervisor_questions
          WHERE status = 'open' AND json_extract(draft_json, '$.asked_by') LIKE '%:' || ?",
    )
    .bind(request_id)
    .fetch_all(pool)
    .await
    .unwrap();
    let text = match asked.is_empty() {
        true => "Done.".to_owned(),
        false => format!("Question {}", asked.join(", ")),
    };
    match channel.channel_key.strip_prefix("chat:") {
        Some(thread) => {
            crate::supervisor::system_work::tests::store_chat_reply(pool, thread, &text).await;
        }
        None => {
            let id = format!("reply:{request_id}");
            append(pool, Role::Supervisor, &text, &[], &id, now_ms())
                .await
                .unwrap();
        }
    }
}

/// Ends the turn of the message `request_id` as the channel does, with its reply when it completed.
async fn settle(pool: &SqlitePool, channel: &OwnerChannel, request_id: &str, ended: TurnEnded) {
    if ended == TurnEnded::Completed {
        store_reply(pool, channel, request_id).await;
    }
    let mut conn = pool.acquire().await.unwrap();
    match channel.channel_key.strip_prefix("chat:") {
        Some(thread) => {
            crate::supervisor::questions::settle_chat_turn(&mut conn, thread, request_id, ended)
                .await
        }
        None => {
            crate::supervisor::questions::settle_turn(&mut conn, "phone", request_id, ended).await
        }
    }
    .unwrap();
}

/// One owner message of `channel`, whose model submits work or calls no tool, up to the end of its
/// turn; what the hub did with it.
async fn say(
    tools: &dyn WorkToolHandler,
    channel: &OwnerChannel,
    request_id: &str,
    text: &str,
    submits: bool,
) -> Vec<SubmitOutcome> {
    let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
    let turn = AppTurnGuard::begin_on(runtime.turns(), channel.clone(), request_id, text);
    if submits {
        let call = request(channel.scope(), Some(turn.token()), submit());
        tools.handle(call).await.unwrap();
    }
    tools.finish_turn(&channel.scope(), turn.token()).await;
    turn.outcomes()
}

/// In the app and in a panel chat a project on two hosts is picked by number and its host by the
/// next number, whatever the model calls. A stop after the host question was stored takes it back
/// and opens the project question; a stop after that reply was delivered changes nothing; a message
/// run again finishes its own answer once.
#[tokio::test]
async fn a_project_and_its_host_are_picked_by_two_numbers_and_undone_as_one() {
    use crate::supervisor::system_work::tests::{goal_targets, open_questions, two_host_pool};
    let chat = OwnerChannel {
        channel_key: "chat:thr-two".into(),
        ..APP_TURNS
    };
    for (channel, submits) in [
        (APP_TURNS, true),
        (APP_TURNS, false),
        (chat.clone(), true),
        (chat, false),
    ] {
        let pool = two_host_pool().await;
        let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
        let tools: Box<dyn WorkToolHandler> = if channel == APP_TURNS {
            Box::new(AppWorkTools::new(pool.clone(), runtime))
        } else {
            Box::new(SupervisorChatWorkTools::new(pool.clone(), runtime))
        };
        let tools = tools.as_ref();
        let done = TurnEnded::Completed;
        say(tools, &channel, "req-two1", "고쳐줘", true).await;
        settle(&pool, &channel, "req-two1", done).await;

        say(tools, &channel, "req-two2", "1", submits).await;
        assert_eq!(open_questions(&pool, "host").await, 1);
        settle(&pool, &channel, "req-two2", TurnEnded::Cut).await;
        assert_eq!(open_questions(&pool, "host").await, 0, "nobody read it");
        assert_eq!(open_questions(&pool, "project").await, 1);
        assert_eq!(goals(&pool).await, 0);

        for ended in [TurnEnded::RunsAgain, done] {
            let outcomes = say(tools, &channel, "req-two3", "1", submits).await;
            let [SubmitOutcome::NeedsChoice { missing, .. }] = outcomes.as_slice() else {
                panic!("{outcomes:?}");
            };
            assert_eq!(missing, "host");
            assert_eq!(open_questions(&pool, "host").await, 1);
            assert_eq!(open_questions(&pool, "project").await, 0);
            settle(&pool, &channel, "req-two3", ended).await;
        }
        settle(&pool, &channel, "req-two3", TurnEnded::Cut).await;
        assert_eq!(open_questions(&pool, "host").await, 1, "he read it");
        assert_eq!(open_questions(&pool, "project").await, 0);

        for _ in 0..2 {
            let outcomes = say(tools, &channel, "req-two4", "2", submits).await;
            assert!(
                matches!(outcomes.as_slice(), [SubmitOutcome::Admitted(_)]),
                "{outcomes:?}"
            );
            settle(&pool, &channel, "req-two4", done).await;
            let ferryx = ("ferryx".to_owned(), "host-b".to_owned());
            assert_eq!(goal_targets(&pool).await, [ferryx]);
        }
    }
}

/// A chosen project that is on no host leaves no host to pick: the owner picks another project.
#[tokio::test]
async fn a_chosen_project_without_a_host_asks_for_another_project() {
    let pool = many_project_pool().await;
    let supervisor_id = ensure_identity(&pool, OWNER).await.unwrap().supervisor_id;
    create_project(&pool, &supervisor_id, "zeta", "github.com/example/zeta")
        .await
        .unwrap();
    let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
    let tools = AppWorkTools::new(pool.clone(), runtime.clone());
    let asked = AppTurnGuard::begin(runtime.turns(), "req-none1", "고쳐줘");
    tools
        .handle(app(Some(asked.token()), submit()))
        .await
        .unwrap();
    drop(asked);
    let (first, _) = newest_question(&pool, "project").await;

    let chosen = AppTurnGuard::begin_for_question(runtime.turns(), "req-none2", "zeta", &first);
    let outcome = tools
        .handle(app(Some(chosen.token()), submit()))
        .await
        .unwrap();
    drop(chosen);
    settle(&pool, &APP_TURNS, "req-none2", TurnEnded::Completed).await;
    assert_eq!(outcome["missing"], "project", "{outcome}");
    assert!(outcome.to_string().contains("ferryx"), "{outcome}");
    let (second, status) = newest_question(&pool, "project").await;
    assert_ne!(second, first);
    assert_eq!(status, "open");
    assert_eq!(goals(&pool).await, 0);
}

/// A turn stopped before its answer is recorded, while its tool call runs on, starts no goal and
/// leaves its question open, whether the message named the question or is a bare number.
#[tokio::test]
async fn a_stop_before_a_question_answer_is_recorded_starts_no_goal() {
    for by_id in [true, false] {
        let pool = many_project_pool().await;
        let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
        let tools = AppWorkTools::new(pool.clone(), runtime.clone());
        t21_submit(&tools, "req-early1", "고쳐줘").await;
        let (question_id, _) = newest_question(&pool, "project").await;

        let turn = if by_id {
            AppTurnGuard::begin_for_question(runtime.turns(), "req-early2", "1", &question_id)
        } else {
            AppTurnGuard::begin(runtime.turns(), "req-early2", "1")
        };
        let token = turn.token();
        // The turn is gone by the time the call's first write to the question returns.
        let mut stopped = Some(turn);
        {
            let mut conn = pool.acquire().await.unwrap();
            let mut handle = conn.lock_handle().await.unwrap();
            handle.set_update_hook(move |change| {
                if change.table == "supervisor_questions" {
                    drop(stopped.take());
                }
            });
        }
        let refused = tools.handle(app(Some(token), submit())).await.unwrap_err();
        assert_eq!(refused.code, "SUPERVISOR_WORK_STALE", "by id: {by_id}");
        assert_eq!(goals(&pool).await, 0);
        assert_eq!(newest_question(&pool, "project").await.1, "open");

        let next =
            AppTurnGuard::begin_for_question(runtime.turns(), "req-early3", "1", &question_id);
        let admitted = tools
            .handle(app(Some(next.token()), submit()))
            .await
            .unwrap();
        assert_eq!(admitted["outcome"], "admitted", "{admitted}");
        assert_eq!(goals(&pool).await, 1);
    }
}

/// The next run of a cut-off answer is finished also when its model calls no work tool, once, and
/// the turn's reply can name the goal. A turn that answered nothing finishes nothing.
#[tokio::test]
async fn a_question_answer_cut_off_before_admission_is_finished_without_a_submit() {
    let pool = many_project_pool().await;
    let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
    let tools = AppWorkTools::new(pool.clone(), runtime.clone());

    let asked = AppTurnGuard::begin(runtime.turns(), "req-quiet1", "고쳐줘");
    tools
        .handle(app(Some(asked.token()), submit()))
        .await
        .unwrap();
    let question_id: String = sqlx::query_scalar(
        "SELECT question_id FROM supervisor_questions WHERE owner_principal = ? AND status = 'open'",
    )
    .bind(OWNER)
    .fetch_one(&pool)
    .await
    .unwrap();
    let actor = APP_TURNS.actor(OWNER, "req-quiet2", "1");
    let answered = crate::supervisor::questions::answer_question(&pool, &actor, &question_id, "1")
        .await
        .unwrap()
        .expect("option 1 answers the question");

    let other = AppTurnGuard::begin(runtime.turns(), "req-quiet3", "hello");
    tools.finish_turn(&app_scope(), other.token()).await;
    assert!(other.outcomes().is_empty());
    assert_eq!(goals(&pool).await, 0);

    for _ in 0..2 {
        let again = AppTurnGuard::begin(runtime.turns(), "req-quiet2", "1");
        tools.finish_turn(&app_scope(), again.token()).await;
        let outcomes = again.outcomes();
        assert!(
            matches!(outcomes.as_slice(), [SubmitOutcome::Admitted(_)]),
            "{outcomes:?}"
        );
        assert_eq!(goals(&pool).await, 1);
    }
    assert_eq!(goal_target(&pool).await.0, answered.selected);
}

/// The next run of a cut-off answer wants to queue work and is refused: the question opens again
/// and its work does not start in place of what was refused.
#[tokio::test]
async fn a_refused_backlog_item_starts_no_work_of_the_answered_question() {
    let pool = many_project_pool().await;
    let tools = t21_tools(&pool);
    t21_submit(&tools, "req-refused1", "고쳐줘").await;
    let (question_id, _) = newest_question(&pool, "project").await;
    let actor = APP_TURNS.actor(OWNER, "req-refused2", "1");
    crate::supervisor::questions::answer_question(&pool, &actor, &question_id, "1")
        .await
        .unwrap()
        .expect("option 1 answers the question");

    let turn = t21_turn("req-refused2", "1");
    let add = WorkToolCall::BacklogAdd {
        title: "readme fix".into(),
        requirements: vec![r#"Tests pass | check: command ["cargo","test"]"#.into()],
        project: Some("no such project".into()),
        cwd: None,
        checks: Vec::new(),
        priority: 2,
    };
    let refused = tools.handle(app(Some(turn.token()), add)).await;
    refused.unwrap_err();
    tools.finish_turn(&app_scope(), turn.token()).await;

    assert!(turn.outcomes().is_empty());
    assert_eq!(goals(&pool).await, 0);
    let open = (question_id, "open".to_owned());
    assert_eq!(newest_question(&pool, "project").await, open);
}

/// The next run of a cut-off answer sends the owner's words to a running goal instead: the work
/// the question held is not admitted on top of it, at the end of the turn or by a later run.
#[tokio::test]
async fn a_cut_off_answer_that_corrects_running_work_admits_nothing_else() {
    use crate::supervisor::questions::{answer_question, ask, QuestionDraft, QuestionOption};
    let pool = owner_pool().await;
    let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
    let tools = AppWorkTools::new(pool.clone(), runtime.clone());
    let running = AppTurnGuard::begin(runtime.turns(), "req-turned1", WORK);
    let submitted = tools
        .handle(app(Some(running.token()), submit()))
        .await
        .unwrap();
    drop(running);
    let goal_id = submitted["receipt"]["goal_id"].as_str().unwrap().to_owned();

    let actor = APP_TURNS.actor(OWNER, "req-turned2", "1");
    let requirements = ["done.txt contains DONE | check: command [\"cargo\",\"test\"]".to_owned()];
    let draft = QuestionDraft {
        work: submit_from_call(
            "Write done.txt",
            &requirements,
            &[],
            WorkerPreference::Any,
            &actor,
        )
        .unwrap(),
        supervisor_id: ensure_identity(&pool, OWNER).await.unwrap().supervisor_id,
        owner_principal: OWNER.into(),
        adapter: ChannelProvider::DESKTOP,
        conversation_id: "app:req-turned0".into(),
        channel_id: "app".into(),
        thread_id: String::new(),
        missing: "project".into(),
        parts: Vec::new(),
        asked_by: None,
        follows: None,
    };
    let options = [QuestionOption {
        id: projects(&pool).await[0].0.clone(),
        name: "ferryx".into(),
        path: None,
    }];
    let (question_id, _) = ask(&pool, &draft, &options).await.unwrap();
    // The first run got as far as marking the question answered.
    answer_question(&pool, &actor, &question_id, "1")
        .await
        .unwrap()
        .expect("option 1 answers the question");

    let again = AppTurnGuard::begin(runtime.turns(), "req-turned2", "1");
    let corrected = tools
        .handle(app(Some(again.token()), correct(&goal_id, "Take option 1")))
        .await
        .unwrap();
    assert_eq!(corrected["revision"], 2);
    tools.finish_turn(&app_scope(), again.token()).await;
    assert!(again.outcomes().is_empty());
    drop(again);
    let later = AppTurnGuard::begin(runtime.turns(), "req-turned2", "1");
    tools.finish_turn(&app_scope(), later.token()).await;
    assert_eq!(goals(&pool).await, 1);
    let status: String =
        sqlx::query_scalar("SELECT status FROM supervisor_questions WHERE question_id = ?")
            .bind(&question_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "superseded");
}

/// Silence (a turn without question_id) leaves the open question unchanged.
#[tokio::test]
async fn silence_leaves_question_open() {
    let pool = many_project_pool().await;
    let tools = AppWorkTools::new(
        pool.clone(),
        crate::supervisor::SupervisorRuntime::of_test_thread(),
    );

    let asked = AppTurnGuard::begin(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-silence1",
        "고쳐줘",
    );
    let outcome = tools
        .handle(app(Some(asked.token()), submit()))
        .await
        .unwrap();
    assert_eq!(outcome["missing"], "project");

    let status_before: String = sqlx::query_scalar(
        "SELECT status FROM supervisor_questions WHERE owner_principal = ? AND status = 'open'",
    )
    .bind(OWNER)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status_before, "open");

    // A turn that sends no question id.
    let silent = AppTurnGuard::begin(
        crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-silence2",
        "hello",
    );
    let status_res = tools
        .handle(app(
            Some(silent.token()),
            WorkToolCall::Status { goal_id: None },
        ))
        .await
        .unwrap();
    assert!(status_res["outcomes"].as_array().unwrap().is_empty());

    let status_after: String = sqlx::query_scalar(
        "SELECT status FROM supervisor_questions WHERE owner_principal = ? AND status = 'open'",
    )
    .bind(OWNER)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status_after, "open", "silence never answers");
}
