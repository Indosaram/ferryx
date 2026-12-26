import Foundation

/// What a supervisor chat send answered, as CarPlay speaks it.
enum CarPlayChatOutcome: Equatable {
    /// The turn finished on the lease holder: its reply text.
    case reply(String)
    /// A standby with no reachable holder kept the send in its outbox (`202 {status: "queued"}`).
    case queued
    /// The turn still runs on the holder (`202 {status: "running"}`, or `409 TURN_IN_PROGRESS` for
    /// the same `requestId`); the reply reaches the phone as a push.
    case running
    /// The turn ran and failed on the holder.
    case failed
}

/// A structured refusal from a Ferryx route (`{error: {code, message, details}}`).
struct CarPlayChatRefusal: Equatable {
    let code: String
    let holderMachineId: String?
    let holderLabel: String?
}

/// The wire side of CarPlay's supervisor chat: the routes, the bodies, and what each answer
/// means. `HTTPCarPlayPanelClient` does the I/O; everything here is pure so the macOS test runs it.
enum CarPlayChat {
    /// The top-level thread CarPlay talks in; found by title, created when missing.
    static let threadTitle = "CarPlay"
    static let threadsPath = "api/v1/supervisor/chat/threads"
    static let threadListQuery = "topLevelOnly=true&limit=200"
    /// Where the found thread id is remembered, per gateway (`ferryx.*` storage key).
    static let threadIdDefaultsPrefix = "ferryx.carplay.chatThreadId."

    static let queuedSpeech = "Queued. Your supervisor will run this when the main computer is reachable."
    static let runningSpeech = "Your supervisor is working on it. The answer will reach your phone."
    static let failedSpeech = "Your supervisor could not answer that."
    static let emptySpeech = "The supervisor had nothing to say."

    private static let pathSegmentAllowed = CharacterSet.urlPathAllowed.subtracting(
        CharacterSet(charactersIn: "/:?#[]@!$&'()*+,;=%")
    )

    static func turnsPath(threadId: String) -> String {
        let encoded = threadId.addingPercentEncoding(withAllowedCharacters: pathSegmentAllowed) ?? threadId
        return "\(threadsPath)/\(encoded)/turns"
    }

    /// The `POST .../turns` body. The car context goes in as `systemContext`, so the holder's
    /// harness answers briefly and knows which session the person means.
    static func turnBody(prompt: String, requestId: String, mentions: [String]) throws -> Data {
        var context = "The person is driving and hears the answer read aloud by CarPlay. Answer in one or two short sentences."
        if !mentions.isEmpty {
            context += " They are asking about Ferryx session \(mentions.joined(separator: ", "))."
        }
        let body: [String: Any] = [
            "prompt": prompt,
            "requestId": requestId,
            "systemContext": context,
        ]
        return try JSONSerialization.data(withJSONObject: body)
    }

    static func createThreadBody() throws -> Data {
        try JSONSerialization.data(withJSONObject: ["title": threadTitle])
    }

    private struct WireThread: Decodable {
        let threadId: String
        let title: String?
        let parentThreadId: String?
    }

    private struct WireThreadList: Decodable {
        let threads: [WireThread]
    }

    /// The CarPlay thread in a `GET threads` answer: the first top-level thread with its title.
    static func carPlayThreadId(inList body: Data) -> String? {
        guard let list = try? JSONDecoder().decode(WireThreadList.self, from: body) else { return nil }
        return list.threads.first { $0.parentThreadId == nil && $0.title == threadTitle }?.threadId
    }

    /// The id of the thread a `POST threads` created.
    static func createdThreadId(_ body: Data) -> String? {
        (try? JSONDecoder().decode(WireThread.self, from: body))?.threadId
    }

    private struct WireTurn: Decodable {
        let content: String
    }

    private struct WireTurnAnswer: Decodable {
        let status: String
        let assistantTurn: WireTurn?
    }

    /// What a `2xx` from `POST .../turns` means: `200` carries the finished turn, `202` a deferral.
    static func turnOutcome(status: Int, body: Data) -> CarPlayChatOutcome? {
        guard let answer = try? JSONDecoder().decode(WireTurnAnswer.self, from: body) else { return nil }
        switch (status, answer.status) {
        case (200, "completed"): return .reply(answer.assistantTurn?.content ?? "")
        case (200, "error"): return .failed
        case (202, "queued"): return .queued
        case (202, "running"): return .running
        default: return nil
        }
    }

    /// What a refused `POST .../turns` means for the send.
    enum TurnRefusal: Equatable {
        /// The holder already runs this `requestId` (`TURN_IN_PROGRESS`).
        case running
        /// The relay lost the holder's answer (`REFERENCE_OUTCOME_UNKNOWN`): the turn may run or
        /// may never have arrived. Resending the same `requestId` is safe; the holder runs it once.
        case resend
        /// The thread is gone (`NOT_FOUND`).
        case threadGone
        /// Any other refusal.
        case error
    }

    static func turnRefusal(code: String?) -> TurnRefusal {
        switch code {
        case "TURN_IN_PROGRESS": return .running
        case "REFERENCE_OUTCOME_UNKNOWN": return .resend
        case "NOT_FOUND": return .threadGone
        default: return .error
        }
    }

    private struct WireRefusal: Decodable {
        struct Details: Decodable {
            let holderMachineId: String?
            let holderLabel: String?
        }

        struct Body: Decodable {
            let code: String
            let details: Details?
        }

        let error: Body
    }

    /// The structured refusal in an error answer; `nil` when the body is not one.
    static func refusal(_ body: Data) -> CarPlayChatRefusal? {
        guard let wire = try? JSONDecoder().decode(WireRefusal.self, from: body) else { return nil }
        return CarPlayChatRefusal(
            code: wire.error.code,
            holderMachineId: wire.error.details?.holderMachineId.flatMap { $0.isEmpty ? nil : $0 },
            holderLabel: wire.error.details?.holderLabel.flatMap { $0.isEmpty ? nil : $0 }
        )
    }

    /// The same gateway addressed at `holderMachineId`: a relay base URL names its machine as
    /// `.../host/<machineId>`, so that segment is swapped. `nil` when the base names no machine
    /// (a direct-paired host), or already names the holder.
    static func holderBaseURL(_ base: URL, holderMachineId: String) -> URL? {
        guard var components = URLComponents(url: base, resolvingAgainstBaseURL: true) else { return nil }
        var segments = components.percentEncodedPath.split(separator: "/", omittingEmptySubsequences: false).map(String.init)
        guard let hostIndex = segments.lastIndex(of: "host"), hostIndex + 1 < segments.count else { return nil }
        guard let encoded = holderMachineId.addingPercentEncoding(withAllowedCharacters: pathSegmentAllowed),
              !encoded.isEmpty,
              segments[hostIndex + 1] != encoded
        else { return nil }
        segments[hostIndex + 1] = encoded
        components.percentEncodedPath = segments.joined(separator: "/")
        return components.url
    }

    static func speech(for outcome: CarPlayChatOutcome) -> String {
        speech(for: outcome, locale: "en-US")
    }

    static func speech(for outcome: CarPlayChatOutcome, locale: String) -> String {
        let strings = CarPlayLocalizedStrings.forIdentifier(locale)
        switch outcome {
        case .reply(let text):
            let spoken = UtteranceGrammar.capSpokenReply(text, locale: locale)
            return spoken.isEmpty ? strings.emptySpeech : spoken
        case .queued: return strings.queuedSpeech
        case .running: return strings.runningSpeech
        case .failed: return strings.failedSpeech
        }
    }

    static func standbySpeech(holderLabel: String?) -> String {
        "Your supervisor runs on \(holderLabel ?? "another computer"), which the car cannot reach. Open Ferryx on your phone."
    }

    static func standbySpeech(holderLabel: String?, locale: String) -> String {
        CarPlayLocalizedStrings.forIdentifier(locale).standbySpeech(holderLabel: holderLabel)
    }
}
