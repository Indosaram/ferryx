// Run on macOS from mobile/ios-templates/CarPlay:
//   swiftc UtteranceGrammar.swift CarPlayChat.swift CarPlayRustBridge.swift tests/grammar_test.swift -o /tmp/carplay-tests && /tmp/carplay-tests
#if !os(iOS)
import Foundation

@main
enum CarPlayGrammarTests {
    private static var passed = 0
    private static var failed = 0

    private static func expectEqual<T: Equatable>(
        _ actual: T,
        _ expected: T,
        _ name: String,
        file: String = #file,
        line: Int = #line
    ) {
        if actual == expected {
            passed += 1
        } else {
            failed += 1
            fputs("FAIL [\(name)] (\(file):\(line)): got \(actual), expected \(expected)\n", stderr)
        }
    }

    private static func expectTrue(
        _ condition: Bool,
        _ name: String,
        file: String = #file,
        line: Int = #line
    ) {
        if condition {
            passed += 1
        } else {
            failed += 1
            fputs("FAIL [\(name)] (\(file):\(line))\n", stderr)
        }
    }

    static func main() {
        expectEqual(UtteranceGrammar.normalize("Approve."), "approve", "normalize strips period and case")
        expectEqual(UtteranceGrammar.normalize("  Not   now! "), "not now", "normalize collapses whitespace")
        expectEqual(UtteranceGrammar.normalize("Never mind?"), "never mind", "normalize strips question mark")

        expectEqual(
            UtteranceGrammar.resolve("Stop.", options: ["Stop", "Continue"]),
            .option(0),
            "literal option 'Stop' beats control word stop"
        )
        expectEqual(
            UtteranceGrammar.resolve("skip", options: ["Run", "Skip", "Abort"]),
            .option(1),
            "literal option 'Skip' beats control word skip"
        )
        expectEqual(
            UtteranceGrammar.resolve("Repeat", options: ["Repeat", "Cancel"]),
            .option(0),
            "literal option 'Repeat' beats control word repeat"
        )

        for word in ["again", "Repeat."] {
            expectEqual(
                UtteranceGrammar.resolve(word, options: ["Approve", "Reject"]),
                .control(.repeatPrompt),
                "repeat control word: \(word)"
            )
        }
        for word in ["skip", "Next!", "not now"] {
            expectEqual(
                UtteranceGrammar.resolve(word, options: ["Approve", "Reject"]),
                .control(.skip),
                "skip control word: \(word)"
            )
        }
        for word in ["stop", "Never mind."] {
            expectEqual(
                UtteranceGrammar.resolve(word, options: ["Approve", "Reject"]),
                .control(.stop),
                "stop control word: \(word)"
            )
        }

        for word in ["approve", "allow", "yes", "accept", "confirm", "proceed"] {
            expectEqual(
                UtteranceGrammar.resolve(word, options: ["Approve", "Reject"]),
                .option(0),
                "affirmative family '\(word)' maps to Approve"
            )
        }
        for word in ["deny", "reject", "no", "decline", "refuse"] {
            expectEqual(
                UtteranceGrammar.resolve(word, options: ["Approve", "Reject"]),
                .option(1),
                "negative family '\(word)' maps to Reject"
            )
        }
        expectEqual(
            UtteranceGrammar.resolve("no", options: ["Allow once", "Allow always", "Deny"]),
            .option(2),
            "negative family maps to uniquely labelled Deny in 3-option prompt"
        )

        expectEqual(
            UtteranceGrammar.resolve("yes", options: ["Run dry-run", "Cancel"]),
            .option(0),
            "2-option prompt affirmative maps to index 0"
        )
        expectEqual(
            UtteranceGrammar.resolve("no", options: ["Run dry-run", "Cancel"]),
            .option(1),
            "2-option prompt negative maps to index 1"
        )

        expectEqual(
            UtteranceGrammar.resolve("allow", options: ["Allow once", "Allow always", "Deny"]),
            .converse("allow"),
            "ambiguous affirmative across two Allow options falls back to converse"
        )
        expectEqual(
            UtteranceGrammar.resolve("Allow once.", options: ["Allow once", "Allow always", "Deny"]),
            .option(0),
            "literal 'Allow once.' matches option 0"
        )
        expectEqual(
            UtteranceGrammar.resolve("yes", options: ["Option A", "Option B", "Option C"]),
            .converse("yes"),
            "3-option prompt with non-approval labels never guesses"
        )

        expectEqual(
            UtteranceGrammar.resolve("  what does this command touch? ", options: ["Approve", "Reject"]),
            .converse("what does this command touch?"),
            "unmatched sentence falls back to converse"
        )

        let decisions = [
            CarPlayDecision(sessionRef: "h:3", title: "Alpha", kind: "question", question: "Q?", command: nil, promptId: "p3", screenRevision: nil, options: ["A", "B"]),
            CarPlayDecision(sessionRef: "h:2", title: "Zeta", kind: "permission", question: "P?", command: "rm -rf /tmp/x", promptId: "p2", screenRevision: "r2", options: ["Allow", "Deny"]),
            CarPlayDecision(sessionRef: "h:4", title: "Beta", kind: "approval", question: "A?", command: nil, promptId: "p4", screenRevision: "r4", options: ["Approve", "Reject"]),
            CarPlayDecision(sessionRef: "h:1", title: "Deploy", kind: "permission", question: "P2?", command: "cargo publish --dry-run", promptId: "p1", screenRevision: "r1", options: ["Approve", "Reject"]),
        ]
        let sorted = UtteranceGrammar.sortDecisions(decisions)
        expectEqual(
            sorted.map(\.promptId),
            ["p1", "p2", "p4", "p3"],
            "risk ordering permission -> approval -> question then title"
        )

        let spoken = UtteranceGrammar.formatPromptSpeech(
            title: "Deploy",
            question: "Approve or reject?",
            command: "cargo publish --dry-run"
        )
        expectTrue(spoken.contains("Deploy"), "prompt speech contains title")
        expectTrue(spoken.contains("cargo publish --dry-run"), "prompt speech contains full command")
        expectTrue(spoken.contains("Approve or reject?"), "prompt speech contains question")

        expectEqual(
            UtteranceGrammar.capSpokenReply("Build is green. Tests passed."),
            "Build is green. Tests passed.",
            "short 2-sentence reply unchanged"
        )
        expectEqual(
            UtteranceGrammar.capSpokenReply("First sentence. Second sentence. Third sentence."),
            "First sentence. Second sentence. More on your phone.",
            "3-sentence reply capped to 2 sentences with suffix"
        )
        let longReply = String(repeating: "word ", count: 50)
        let cappedLong = UtteranceGrammar.capSpokenReply(longReply)
        expectTrue(cappedLong.hasSuffix("More on your phone."), "long reply ends with More on your phone.")
        expectTrue(cappedLong.count <= 140, "long reply capped within 140 chars (got \(cappedLong.count))")

        chatTests()
        koreanGrammarTests()
        localizationTests()
        rustBridgeTests()

        print("CarPlayGrammarTests: \(passed) passed, \(failed) failed")
        if failed > 0 {
            exit(1)
        }
    }

    private static func json(_ text: String) -> Data {
        Data(text.utf8)
    }

    /// Supervisor chat over the device routes (`CarPlayChat.swift`).
    private static func chatTests() {
        let completed = json(#"{"threadId":"thr-1","requestId":"r1","status":"completed","replayed":false,"userTurn":{"content":"hi"},"assistantTurn":{"content":"Build is green."}}"#)
        expectEqual(CarPlayChat.turnOutcome(status: 200, body: completed), .reply("Build is green."), "200 completed speaks the reply")
        let failedTurn = json(#"{"threadId":"thr-1","requestId":"r1","status":"error","replayed":true,"assistantTurn":null,"error":"harness failed"}"#)
        expectEqual(CarPlayChat.turnOutcome(status: 200, body: failedTurn), .failed, "200 error is a failed turn")
        let queued = json(#"{"status":"queued","requestId":"r1","reason":"holder unreachable"}"#)
        expectEqual(CarPlayChat.turnOutcome(status: 202, body: queued), .queued, "202 queued")
        let running = json(#"{"status":"running","requestId":"r1"}"#)
        expectEqual(CarPlayChat.turnOutcome(status: 202, body: running), .running, "202 running")
        expectEqual(CarPlayChat.turnOutcome(status: 200, body: running), nil, "running is only a 202")
        expectEqual(CarPlayChat.turnOutcome(status: 200, body: json("not json")), nil, "garbage is no outcome")

        expectEqual(
            CarPlayChat.speech(for: .queued),
            "Queued. Your supervisor will run this when the main computer is reachable.",
            "queued speech"
        )
        expectEqual(CarPlayChat.speech(for: .running), CarPlayChat.runningSpeech, "running speech is the short acknowledgement")
        expectEqual(CarPlayChat.speech(for: .reply("  ")), CarPlayChat.emptySpeech, "an empty reply")
        expectEqual(
            CarPlayChat.speech(for: .reply("First. Second. Third.")),
            "First. Second. More on your phone.",
            "a long reply is capped like before"
        )

        let standby = json(#"{"error":{"code":"SUPERVISOR_STANDBY","message":"runs on Studio","retryable":false,"requestId":"x","details":{"holderMachineId":"studio","holderLabel":"Studio"}}}"#)
        expectEqual(
            CarPlayChat.refusal(standby),
            CarPlayChatRefusal(code: "SUPERVISOR_STANDBY", holderMachineId: "studio", holderLabel: "Studio"),
            "a standby refusal names the holder"
        )
        let inProgress = json(#"{"error":{"code":"TURN_IN_PROGRESS","message":"running","details":{}}}"#)
        expectEqual(CarPlayChat.refusal(inProgress)?.code, "TURN_IN_PROGRESS", "a refusal without a holder")
        expectEqual(CarPlayChat.refusal(inProgress)?.holderMachineId, nil, "no holder named")
        expectEqual(CarPlayChat.refusal(completed), nil, "a success is no refusal")
        expectEqual(CarPlayChat.turnRefusal(code: "TURN_IN_PROGRESS"), .running, "a send already running")
        let unknown = json(#"{"error":{"code":"REFERENCE_OUTCOME_UNKNOWN","message":"answer lost","details":{}}}"#)
        expectEqual(
            CarPlayChat.turnRefusal(code: CarPlayChat.refusal(unknown)?.code),
            .resend,
            "a lost answer is resent with the same requestId, not spoken as a failure"
        )
        expectEqual(CarPlayChat.turnRefusal(code: "NOT_FOUND"), .threadGone, "a gone thread")
        expectEqual(CarPlayChat.turnRefusal(code: "FORBIDDEN"), .error, "another refusal")
        expectEqual(CarPlayChat.turnRefusal(code: nil), .error, "no refusal body")

        let list = json(#"{"threads":[{"threadId":"thr-child","title":"CarPlay","parentThreadId":"thr-x"},{"threadId":"thr-other","title":"Release"},{"threadId":"thr-car","title":"CarPlay","parentThreadId":null}]}"#)
        expectEqual(CarPlayChat.carPlayThreadId(inList: list), "thr-car", "the top-level CarPlay thread is reused")
        expectEqual(CarPlayChat.carPlayThreadId(inList: json(#"{"threads":[]}"#)), nil, "no CarPlay thread yet")
        expectEqual(CarPlayChat.createdThreadId(json(#"{"threadId":"thr-new","title":"CarPlay"}"#)), "thr-new", "a created thread")

        expectEqual(CarPlayChat.turnsPath(threadId: "thr a/b"), "api/v1/supervisor/chat/threads/thr%20a%2Fb/turns", "the thread id is one path segment")
        if let body = try? CarPlayChat.turnBody(prompt: "status?", requestId: "req-1", mentions: ["mac:s1"]),
           let object = try? JSONSerialization.jsonObject(with: body) as? [String: Any] {
            expectEqual(object["prompt"] as? String, "status?", "turn body prompt")
            expectEqual(object["requestId"] as? String, "req-1", "turn body requestId")
            expectTrue((object["systemContext"] as? String)?.contains("mac:s1") == true, "turn body names the session")
        } else {
            expectTrue(false, "turn body encodes")
        }

        let relay = URL(string: "https://relay.example.test/host/mac-a")!
        expectEqual(
            CarPlayChat.holderBaseURL(relay, holderMachineId: "studio")?.absoluteString,
            "https://relay.example.test/host/studio",
            "a relay base is re-aimed at the holder"
        )
        expectEqual(
            CarPlayChat.holderBaseURL(URL(string: "https://relay.example.test/host/mac-a/")!, holderMachineId: "studio")?.absoluteString,
            "https://relay.example.test/host/studio/",
            "a trailing slash is kept"
        )
        expectEqual(CarPlayChat.holderBaseURL(relay, holderMachineId: "mac-a"), nil, "already the holder: no retry")
        expectEqual(CarPlayChat.holderBaseURL(URL(string: "https://192.168.1.5:9443")!, holderMachineId: "studio"), nil, "a direct host names no machine")
        expectTrue(CarPlayChat.standbySpeech(holderLabel: "Studio").contains("Studio"), "standby speech names the holder")
    }

    private static func koreanGrammarTests() {
        expectEqual(UtteranceGrammar.normalize("승인!"), "승인", "normalize preserves Hangul and strips punctuation")
        expectEqual(UtteranceGrammar.normalize("  한번   더? "), "한번 더", "normalize preserves Hangul spacing")

        for word in ["다시", "반복", "한번 더", "한 번 더"] {
            expectEqual(
                UtteranceGrammar.resolve(word, options: ["Approve", "Reject"]),
                .control(.repeatPrompt),
                "Korean repeat control word: \(word)"
            )
        }
        for word in ["건너뛰기", "넘어가", "다음", "스킵"] {
            expectEqual(
                UtteranceGrammar.resolve(word, options: ["Approve", "Reject"]),
                .control(.skip),
                "Korean skip control word: \(word)"
            )
        }
        for word in ["그만", "종료", "취소", "끝", "멈춰", "됐어"] {
            expectEqual(
                UtteranceGrammar.resolve(word, options: ["Approve", "Reject"]),
                .control(.stop),
                "Korean stop control word: \(word)"
            )
        }

        expectEqual(
            UtteranceGrammar.resolve("취소.", options: ["실행", "취소"]),
            .option(1),
            "literal Korean option '취소' beats stop control word"
        )
        expectEqual(
            UtteranceGrammar.resolve("다음", options: ["이전", "다음"]),
            .option(1),
            "literal Korean option '다음' beats skip control word"
        )

        for word in ["승인", "허용", "예", "네", "응", "진행", "좋아", "확인", "수락"] {
            expectEqual(
                UtteranceGrammar.resolve(word, options: ["Approve", "Reject"]),
                .option(0),
                "Korean affirmative '\(word)' maps to Approve"
            )
            expectEqual(
                UtteranceGrammar.resolve(word, options: ["허용", "거부"]),
                .option(0),
                "Korean affirmative '\(word)' maps to Korean 허용"
            )
        }
        for word in ["거부", "거절", "아니오", "아니", "거절해", "안돼", "중단"] {
            expectEqual(
                UtteranceGrammar.resolve(word, options: ["Approve", "Reject"]),
                .option(1),
                "Korean negative '\(word)' maps to Reject"
            )
            expectEqual(
                UtteranceGrammar.resolve(word, options: ["허용", "거부"]),
                .option(1),
                "Korean negative '\(word)' maps to Korean 거부"
            )
        }
        expectEqual(
            UtteranceGrammar.resolve("거절", options: ["한 번 허용", "항상 허용", "거부"]),
            .option(2),
            "Korean negative maps to uniquely labelled 거부 in 3-option prompt"
        )
        expectEqual(
            UtteranceGrammar.resolve("허용", options: ["한 번 허용", "항상 허용", "거부"]),
            .converse("허용"),
            "ambiguous Korean affirmative across two 허용 options falls back to converse"
        )
        expectEqual(
            UtteranceGrammar.resolve("이 명령어가 어떤 파일을 지워?", options: ["허용", "거부"]),
            .converse("이 명령어가 어떤 파일을 지워?"),
            "unmatched Korean sentence falls back to converse"
        )

        for word in ["stop", "Never mind!", "nevermind", "그만", "종료.", "취소", "끝!", "멈춰", "됐어"] {
            expectTrue(UtteranceGrammar.isStopCommand(word), "isStopCommand true for '\(word)'")
        }
        for sentence in ["", "   ", "stop the build", "빌드 멈춰줘", "what is the status?"] {
            expectEqual(UtteranceGrammar.isStopCommand(sentence), false, "isStopCommand false for '\(sentence)'")
        }
    }

    private static func localizationTests() {
        let ko = CarPlayLocalizedStrings.forIdentifier("ko-KR")
        let koShort = CarPlayLocalizedStrings.forIdentifier("ko")
        let en = CarPlayLocalizedStrings.forIdentifier("en-US")
        let other = CarPlayLocalizedStrings.forIdentifier("ja-JP")

        expectTrue(ko.isKorean, "ko-KR is Korean")
        expectTrue(koShort.isKorean, "ko is Korean")
        expectEqual(en.isKorean, false, "en-US is English")
        expectEqual(other.isKorean, false, "non-ko falls back to English")

        expectEqual(ko.moreOnPhoneSuffix, "더 자세한 내용은 폰에서 확인하세요.", "Korean more-on-phone suffix")
        expectEqual(en.moreOnPhoneSuffix, "More on your phone.", "English more-on-phone suffix")
        expectEqual(ko.talkToSupervisorTitle, "수퍼바이저와 대화하기", "Korean root row title")
        expectEqual(en.talkToSupervisorTitle, "Talk to Supervisor", "English root row title")
        expectEqual(
            ko.rootSubtitle(hostLabel: "Studio", pendingCount: 2),
            "Studio · 대기 중인 요청 2건",
            "Korean root subtitle with host and count"
        )
        expectEqual(
            en.rootSubtitle(hostLabel: "Studio", pendingCount: 2),
            "Studio · 2 pending",
            "English root subtitle with host and count"
        )

        let koCapped = UtteranceGrammar.capSpokenReply(
            "첫 번째 문장입니다. 두 번째 문장입니다. 세 번째 문장입니다.",
            locale: "ko-KR"
        )
        expectEqual(
            koCapped,
            "첫 번째 문장입니다. 두 번째 문장입니다. 더 자세한 내용은 폰에서 확인하세요.",
            "Korean 3-sentence reply capped with Korean suffix"
        )
        let koLong = String(repeating: "테스트문장 ", count: 40)
        let koCappedLong = UtteranceGrammar.capSpokenReply(koLong, locale: "ko-KR")
        expectTrue(koCappedLong.hasSuffix("더 자세한 내용은 폰에서 확인하세요."), "Korean long reply ends with Korean suffix")
        expectTrue(koCappedLong.count <= 140, "Korean long reply stays within 140 chars (got \(koCappedLong.count))")

        expectEqual(
            CarPlayChat.speech(for: .reply("첫째. 둘째. 셋째."), locale: "ko-KR"),
            "첫째. 둘째. 더 자세한 내용은 폰에서 확인하세요.",
            "CarPlayChat localized reply capping"
        )
        expectTrue(
            CarPlayChat.standbySpeech(holderLabel: "Studio", locale: "ko-KR").contains("Studio"),
            "Korean standby speech names holder"
        )
        expectTrue(
            UtteranceGrammar.formatPromptSpeech(
                title: "배포",
                question: "승인할까요?",
                command: "cargo test",
                locale: "ko-KR"
            ).contains("명령어: cargo test"),
            "Korean prompt speech uses Korean command prefix"
        )
    }

    private static func rustBridgeTests() {
        let statusJson = json(#"{"signedIn":true,"mode":"account","hostLabel":"Studio","liveAvailable":true,"liveProvider":"openai","pendingDecisionCount":2,"errorCode":null,"errorMessage":null}"#)
        let status = CarPlayBridgeCodec.decodeStatus(from: statusJson)
        expectEqual(
            status,
            CarPlayBridgeStatus(
                signedIn: true,
                mode: .account,
                hostLabel: "Studio",
                liveAvailable: true,
                liveProvider: "openai",
                pendingDecisionCount: 2,
                errorCode: nil,
                errorMessage: nil
            ),
            "decodeStatus account + liveAvailable"
        )
        expectEqual(
            CarPlayBridgeCodec.decodeStatus(from: json("bad json")),
            .unreachableFallback,
            "decodeStatus falls back to unreachable on invalid JSON"
        )

        expectEqual(CarPlayBridgeError.from(errorCode: "notSignedIn"), .notSignedIn, "camelCase notSignedIn")
        expectEqual(CarPlayBridgeError.from(errorCode: "not_signed_in"), .notSignedIn, "snake_case not_signed_in")
        expectEqual(CarPlayBridgeError.from(errorCode: "NOT_PERMITTED"), .notPermitted, "SCREAMING_SNAKE NOT_PERMITTED")
        expectEqual(CarPlayBridgeError.from(errorCode: "machineKeyChanged"), .machineKeyChanged, "camelCase machineKeyChanged")
        expectEqual(CarPlayBridgeError.from(errorCode: "machine_key_changed"), .machineKeyChanged, "snake_case machine_key_changed")
        expectEqual(CarPlayBridgeError.from(errorCode: "stale"), .stale, "stale error")
        expectEqual(
            CarPlayBridgeError.from(errorCode: "SUPERVISOR_STANDBY", holderLabel: "Mac Studio"),
            .standby(holderLabel: "Mac Studio"),
            "standby error keeps holder label"
        )
        expectEqual(CarPlayBridgeError.from(errorCode: "unreachable"), .unreachable, "unreachable error")

        if let turnReq = try? CarPlayBridgeCodec.encodeTurnRequest(
            prompt: "빌드 상태 알려줘",
            requestId: "req-42",
            locale: "ko-KR",
            mentions: ["mac:s1"]
        ),
           let obj = try? JSONSerialization.jsonObject(with: turnReq) as? [String: Any]
        {
            expectEqual(obj["prompt"] as? String, "빌드 상태 알려줘", "turn req prompt")
            expectEqual(obj["requestId"] as? String, "req-42", "turn req requestId")
            expectEqual(obj["threadTitle"] as? String, "Car", "turn req threadTitle defaults to Car")
            expectEqual(obj["locale"] as? String, "ko-KR", "turn req locale")
            expectEqual(obj["mentions"] as? [String], ["mac:s1"], "turn req mentions")
        } else {
            expectTrue(false, "encodeTurnRequest succeeds")
        }

        expectEqual(
            try? CarPlayBridgeCodec.decodeTurnOutcome(
                from: json(#"{"ok":true,"status":"completed","reply":"All tests pass."}"#)
            ),
            .reply("All tests pass."),
            "bridge turn completed"
        )
        expectEqual(
            try? CarPlayBridgeCodec.decodeTurnOutcome(from: json(#"{"ok":true,"status":"queued"}"#)),
            .queued,
            "bridge turn queued"
        )
        expectEqual(
            try? CarPlayBridgeCodec.decodeTurnOutcome(from: json(#"{"ok":true,"status":"running"}"#)),
            .running,
            "bridge turn running"
        )
        expectEqual(
            try? CarPlayBridgeCodec.decodeTurnOutcome(from: json(#"{"ok":true,"status":"error"}"#)),
            .failed,
            "bridge turn error status"
        )
        do {
            _ = try CarPlayBridgeCodec.decodeTurnOutcome(
                from: json(#"{"ok":false,"status":"error","errorCode":"SUPERVISOR_STANDBY","holderLabel":"Studio"}"#)
            )
            expectTrue(false, "standby turn refusal must throw")
        } catch let err as CarPlayBridgeError {
            expectEqual(err, .standby(holderLabel: "Studio"), "bridge turn standby error")
        } catch {
            expectTrue(false, "unexpected error type for standby turn")
        }

        let decisionsJson = json(#"{"ok":true,"decisions":[{"sessionRef":"m:1","title":"Build","kind":"permission","question":"Run tests?","command":"cargo test","promptId":"p1","screenRevision":"r1","options":["Approve","Reject"]}]}"#)
        let decodedDecisions = try? CarPlayBridgeCodec.decodeDecisions(from: decisionsJson)
        expectEqual(decodedDecisions?.count, 1, "decodeDecisions count")
        expectEqual(decodedDecisions?.first?.command, "cargo test", "decodeDecisions command")

        if let ansReq = try? CarPlayBridgeCodec.encodeAnswerDecisionRequest(
            sessionRef: "m:1",
            promptId: "p1",
            screenRevision: nil,
            optionIndex: 0
        ),
           let ansObj = try? JSONSerialization.jsonObject(with: ansReq) as? [String: Any]
        {
            expectEqual(ansObj["sessionRef"] as? String, "m:1", "answer req sessionRef")
            expectEqual(ansObj["promptId"] as? String, "p1", "answer req promptId")
            expectTrue(ansObj["screenRevision"] is NSNull, "answer req encodes null screenRevision explicitly")
            expectEqual(ansObj["optionIndex"] as? Int, 0, "answer req optionIndex")
        } else {
            expectTrue(false, "encodeAnswerDecisionRequest succeeds")
        }

        if let liveReq = try? CarPlayBridgeCodec.encodeLiveStartRequest(locale: "ko-KR"),
           let liveObj = try? JSONSerialization.jsonObject(with: liveReq) as? [String: Any]
        {
            expectEqual(liveObj["provider"] as? String, "auto", "live start default provider")
            expectEqual(liveObj["locale"] as? String, "ko-KR", "live start locale")
            expectEqual(liveObj["threadTitle"] as? String, "Car", "live start threadTitle")
            expectEqual(liveObj["includePendingDecisions"] as? Bool, true, "live start includePendingDecisions")
        } else {
            expectTrue(false, "encodeLiveStartRequest succeeds")
        }

        let liveStartJson = json(#"{"ok":true,"sessionId":"lv-1","provider":"gemini","sampleRateInHz":16000,"sampleRateOutHz":24000,"pendingDecisionCount":1}"#)
        expectEqual(
            try? CarPlayBridgeCodec.decodeLiveStart(from: liveStartJson),
            CarPlayLiveSessionInfo(
                sessionId: "lv-1",
                provider: "gemini",
                sampleRateInHz: 16_000,
                sampleRateOutHz: 24_000,
                pendingDecisionCount: 1
            ),
            "decodeLiveStart"
        )

        expectEqual(
            try? CarPlayBridgeCodec.decodeLiveEvent(
                from: json(#"{"type":"ready","sessionId":"lv-1","provider":"openai","sampleRateInHz":16000,"sampleRateOutHz":24000,"pendingDecisionCount":3}"#)
            ),
            .ready(
                sessionId: "lv-1",
                provider: "openai",
                sampleRateInHz: 16_000,
                sampleRateOutHz: 24_000,
                pendingDecisionCount: 3
            ),
            "decodeLiveEvent ready"
        )
        for (raw, expected): (String, CarPlayLiveState) in [
            ("listening", .listening),
            ("thinking", .thinking),
            ("speaking", .speaking),
            ("waiting", .waiting),
        ] {
            expectEqual(
                try? CarPlayBridgeCodec.decodeLiveEvent(
                    from: json("{\"type\":\"state_changed\",\"state\":\"\(raw)\"}")
                ),
                .stateChanged(expected),
                "decodeLiveEvent state_changed \(raw)"
            )
        }
        expectEqual(
            try? CarPlayBridgeCodec.decodeLiveEvent(
                from: json(#"{"type":"caption_delta","role":"assistant","itemId":"it-1","delta":"안녕"}"#)
            ),
            .captionDelta(role: .assistant, itemId: "it-1", delta: "안녕"),
            "decodeLiveEvent caption_delta"
        )
        expectEqual(
            try? CarPlayBridgeCodec.decodeLiveEvent(
                from: json(#"{"type":"caption_done","role":"user","itemId":"it-2","text":"배포해줘"}"#)
            ),
            .captionDone(role: .user, itemId: "it-2", text: "배포해줘"),
            "decodeLiveEvent caption_done"
        )
        expectEqual(
            try? CarPlayBridgeCodec.decodeLiveEvent(from: json(#"{"type":"barge_in_ack"}"#)),
            .bargeInAck,
            "decodeLiveEvent barge_in_ack"
        )
        expectEqual(
            try? CarPlayBridgeCodec.decodeLiveEvent(
                from: json(#"{"type":"tool_status","name":"answer_decision","summary":"Approved build"}"#)
            ),
            .toolStatus(name: "answer_decision", summary: "Approved build"),
            "decodeLiveEvent tool_status"
        )
        expectEqual(
            try? CarPlayBridgeCodec.decodeLiveEvent(
                from: json(#"{"type":"decision_resolved","sessionRef":"m:1","promptId":"p1","optionIndex":0}"#)
            ),
            .decisionResolved(sessionRef: "m:1", promptId: "p1", optionIndex: 0),
            "decodeLiveEvent decision_resolved"
        )
        expectEqual(
            try? CarPlayBridgeCodec.decodeLiveEvent(
                from: json(#"{"type":"error","code":"provider_lost","message":"disconnected"}"#)
            ),
            .error(code: "provider_lost", message: "disconnected"),
            "decodeLiveEvent error"
        )
        expectEqual(
            try? CarPlayBridgeCodec.decodeLiveEvent(
                from: json(#"{"type":"closed","reason":"client_stop"}"#)
            ),
            .closed(reason: "client_stop"),
            "decodeLiveEvent closed"
        )

        // Callback registry lifecycle: safe against late/post-stop lookups.
        final class Counter: @unchecked Sendable {
            private let lock = NSLock()
            private var value = 0
            func add(_ delta: Int) {
                lock.lock()
                value += delta
                lock.unlock()
            }
            func get() -> Int {
                lock.lock()
                defer { lock.unlock() }
                return value
            }
        }
        let registry = CarPlayLiveCallbackRegistry()
        let receivedEvents = Counter()
        let receivedPcmBytes = Counter()
        let (handle, ctx) = registry.register(
            onEvent: { _ in receivedEvents.add(1) },
            onPcm: { receivedPcmBytes.add($0.count) }
        )
        registry.bind(sessionId: "lv-reg", handle: handle)
        expectEqual(registry.activeCount, 1, "registry tracks active live session")
        if let (_, box) = registry.lookup(context: ctx) {
            box.deliverEvent(.bargeInAck)
            box.deliverPcm(Data([1, 2, 3, 4]))
        }
        expectEqual(receivedEvents.get(), 1, "registry delivers live event before silence")
        expectEqual(receivedPcmBytes.get(), 4, "registry delivers live PCM before silence")

        registry.silence(sessionId: "lv-reg")
        if let (_, box) = registry.lookup(context: ctx) {
            box.deliverEvent(.bargeInAck)
            box.deliverPcm(Data([5, 6]))
        }
        expectEqual(receivedEvents.get(), 1, "silenced callback box drops late events")
        expectEqual(receivedPcmBytes.get(), 4, "silenced callback box drops late PCM")

        registry.unregister(handle: handle)
        expectEqual(registry.activeCount, 0, "unregistered handle removed from registry")
        expectTrue(registry.lookup(context: ctx) == nil, "post-unregister lookup returns nil safely")
    }
}
#endif
