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

        print("CarPlayGrammarTests: \(passed) passed, \(failed) failed")
        if failed > 0 {
            exit(1)
        }
    }
}
#endif
