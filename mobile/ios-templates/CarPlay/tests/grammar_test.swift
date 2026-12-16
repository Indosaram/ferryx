// Run on macOS from mobile/ios-templates/CarPlay:
//   swiftc UtteranceGrammar.swift CarPlayChat.swift tests/grammar_test.swift -o /tmp/carplay-tests && /tmp/carplay-tests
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
}
#endif
