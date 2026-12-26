import Foundation

enum UtteranceControl: Equatable {
    case repeatPrompt
    case skip
    case stop
}

enum UtteranceResolution: Equatable {
    case option(Int)
    case control(UtteranceControl)
    case converse(String)
}

struct CarPlayDecision: Codable, Equatable, Sendable {
    let sessionRef: String
    let title: String
    let kind: String
    let question: String
    let command: String?
    let promptId: String
    let screenRevision: String?
    let options: [String]
}

/// Locale-aware prompts and CarPlay template labels (Korean for `ko*`, English otherwise).
struct CarPlayLocalizedStrings: Equatable, Sendable {
    let localeIdentifier: String

    var isKorean: Bool {
        localeIdentifier.lowercased().hasPrefix("ko")
    }

    static func forLocale(_ locale: Locale = .current) -> CarPlayLocalizedStrings {
        CarPlayLocalizedStrings(localeIdentifier: locale.identifier)
    }

    static func forIdentifier(_ identifier: String) -> CarPlayLocalizedStrings {
        CarPlayLocalizedStrings(localeIdentifier: identifier)
    }

    var rootTitle: String { "Ferryx" }

    var talkToSupervisorTitle: String {
        isKorean ? "수퍼바이저와 대화하기" : "Talk to Supervisor"
    }

    func rootSubtitle(hostLabel: String?, pendingCount: Int) -> String? {
        let cleanHost = hostLabel?.trimmingCharacters(in: .whitespacesAndNewlines)
        let host = (cleanHost?.isEmpty == false) ? cleanHost : nil
        if isKorean {
            switch (host, pendingCount > 0) {
            case (let host?, true):
                return "\(host) · 대기 중인 요청 \(pendingCount)건"
            case (let host?, false):
                return host
            case (nil, true):
                return "대기 중인 요청 \(pendingCount)건"
            case (nil, false):
                return nil
            }
        } else {
            switch (host, pendingCount > 0) {
            case (let host?, true):
                return "\(host) · \(pendingCount) pending"
            case (let host?, false):
                return host
            case (nil, true):
                return "\(pendingCount) pending"
            case (nil, false):
                return nil
            }
        }
    }

    var speakingTitleVariants: [String] {
        isKorean ? ["말하는 중"] : ["Speaking", "Reading the request"]
    }

    var listeningTitleVariants: [String] {
        isKorean ? ["듣는 중", "말씀하세요"] : ["Listening", "Go ahead"]
    }

    var thinkingTitleVariants: [String] {
        isKorean ? ["생각하는 중"] : ["Working on it"]
    }

    var waitingTitleVariants: [String] {
        isKorean ? ["대기 중"] : ["Waiting", "Nothing needs you"]
    }

    var moreOnPhoneSuffix: String {
        isKorean ? "더 자세한 내용은 폰에서 확인하세요." : "More on your phone."
    }

    var commandPrefix: String {
        isKorean ? "명령어:" : "Command:"
    }

    var notSignedIn: String {
        isKorean
            ? "폰에서 Ferryx에 로그인한 뒤 다시 이용해 주세요."
            : "Sign in to Ferryx on your phone to use this screen."
    }

    var notPermitted: String {
        isKorean
            ? "이 폰은 더 이상 Ferryx에 접근할 수 없습니다. 앱을 열어 다시 로그인해 주세요."
            : "This phone can no longer act on Ferryx. Open the app to sign in again."
    }

    var machineKeyChanged: String {
        isKorean
            ? "호스트 보안 키가 변경되었습니다. 폰에서 Ferryx 앱을 열어 다시 연결해 주세요."
            : "The host security key changed. Open Ferryx on your phone to reconnect."
    }

    var unreachable: String {
        isKorean
            ? "지금은 Ferryx에 연결할 수 없습니다."
            : "Ferryx is not reachable right now."
    }

    var microphoneDenied: String {
        isKorean
            ? "마이크 권한이 꺼져 있습니다. 설정에서 마이크 권한을 켜 주세요."
            : "Microphone access is off. Turn it on in Settings to answer from the car."
    }

    var readyToTalk: String {
        isKorean ? "말씀하세요." : "Go ahead. I'm listening."
    }

    var allCaughtUpNowListening: String {
        isKorean
            ? "대기 중인 요청을 모두 처리했습니다. 더 하실 말씀이 있으면 말씀하세요."
            : "All caught up. Anything else you want to ask?"
    }

    var openRequestsRemainNowListening: String {
        isKorean
            ? "남은 요청은 폰에 두었습니다. 더 하실 말씀이 있으면 말씀하세요."
            : "Open requests are still on your phone. Anything else you want to ask?"
    }

    var timeIsUpWithOpenRequests: String {
        isKorean
            ? "시간이 초과되었습니다. 남은 요청은 폰에서 확인하세요."
            : "Time is up. Open requests are still on your phone."
    }

    var sessionTimedOut: String {
        isKorean ? "대화 시간이 종료되었습니다." : "Session timed out."
    }

    var noAnswerHeard: String {
        isKorean
            ? "응답이 들리지 않아 폰에 남겨 두었습니다."
            : "No answer heard. Leaving that open on your phone."
    }

    var skipped: String {
        isKorean ? "건너뛰었습니다." : "Skipped."
    }

    var stopping: String {
        isKorean ? "알겠습니다. 종료할게요." : "Okay, stopping."
    }

    var done: String {
        isKorean ? "완료했습니다." : "Done."
    }

    var staleQuestion: String {
        isKorean ? "이미 변경된 요청입니다." : "That question already changed."
    }

    var notOneOfOptions: String {
        isKorean ? "선택지에 없는 항목입니다." : "That is not one of the options."
    }

    var queuedSpeech: String {
        isKorean
            ? "대기열에 등록했습니다. 메인 컴퓨터가 연결되면 처리됩니다."
            : CarPlayChat.queuedSpeech
    }

    var runningSpeech: String {
        isKorean
            ? "수퍼바이저가 처리 중입니다. 답변은 폰으로 전달됩니다."
            : CarPlayChat.runningSpeech
    }

    var failedSpeech: String {
        isKorean
            ? "수퍼바이저가 답변하지 못했습니다."
            : CarPlayChat.failedSpeech
    }

    var emptySpeech: String {
        isKorean
            ? "수퍼바이저의 응답이 없습니다."
            : CarPlayChat.emptySpeech
    }

    func standbySpeech(holderLabel: String?) -> String {
        if isKorean {
            return "수퍼바이저가 \(holderLabel ?? "다른 컴퓨터")에서 실행 중이라 차량에서 연결할 수 없습니다. 폰에서 Ferryx를 열어 주세요."
        }
        return CarPlayChat.standbySpeech(holderLabel: holderLabel)
    }
}

enum UtteranceGrammar {
    static let repeatWords: Set<String> = [
        "again", "repeat",
        "다시", "반복", "한번 더", "한 번 더",
    ]
    static let skipWords: Set<String> = [
        "skip", "next", "not now",
        "건너뛰기", "넘어가", "다음", "스킵",
    ]
    static let stopWords: Set<String> = [
        "stop", "never mind", "nevermind",
        "그만", "종료", "취소", "끝", "멈춰", "됐어",
    ]

    static let affirmativeFamily: Set<String> = [
        "approve", "allow", "yes", "accept", "confirm", "proceed",
        "승인", "허용", "예", "네", "응", "진행", "좋아", "확인", "수락",
    ]
    static let negativeFamily: Set<String> = [
        "deny", "reject", "no", "decline", "refuse",
        "거부", "거절", "아니오", "아니", "거절해", "안돼", "중단",
    ]
    private static let negationModifiers: Set<String> = [
        "not", "dont", "do", "never", "cannot", "cant",
        "안", "않", "말고",
    ]

    static let moreOnPhoneSuffix = "More on your phone."

    static func isStopCommand(_ raw: String) -> Bool {
        let normalized = normalize(raw)
        return !normalized.isEmpty && stopWords.contains(normalized)
    }

    static func normalize(_ raw: String) -> String {
        let lower = raw.lowercased()
        var stripped = ""
        stripped.reserveCapacity(lower.count)
        for scalar in lower.unicodeScalars {
            if CharacterSet.alphanumerics.contains(scalar) {
                stripped.unicodeScalars.append(scalar)
            } else if CharacterSet.whitespacesAndNewlines.contains(scalar) {
                stripped.append(" ")
            } else if scalar == "-" || scalar == "/" {
                stripped.append(" ")
            }
        }
        return stripped
            .split(whereSeparator: { $0.isWhitespace })
            .joined(separator: " ")
    }

    static func resolve(_ raw: String, options: [String]) -> UtteranceResolution {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        let normalized = normalize(trimmed)
        guard !normalized.isEmpty else {
            return .converse("")
        }

        let normalizedOptions = options.map(normalize)
        for (index, label) in normalizedOptions.enumerated() where !label.isEmpty {
            if label == normalized {
                return .option(index)
            }
        }

        if repeatWords.contains(normalized) {
            return .control(.repeatPrompt)
        }
        if skipWords.contains(normalized) {
            return .control(.skip)
        }
        if stopWords.contains(normalized) {
            return .control(.stop)
        }

        if affirmativeFamily.contains(normalized) {
            if let index = matchFamily(
                positive: affirmativeFamily,
                opposite: negativeFamily,
                normalizedOptions: normalizedOptions,
                twoOptionFallbackIndex: 0
            ) {
                return .option(index)
            }
        } else if negativeFamily.contains(normalized) {
            if let index = matchFamily(
                positive: negativeFamily,
                opposite: affirmativeFamily,
                normalizedOptions: normalizedOptions,
                twoOptionFallbackIndex: 1
            ) {
                return .option(index)
            }
        }

        return .converse(trimmed)
    }

    private static func matchFamily(
        positive: Set<String>,
        opposite: Set<String>,
        normalizedOptions: [String],
        twoOptionFallbackIndex: Int
    ) -> Int? {
        let exactMatches = normalizedOptions.enumerated().compactMap { index, label in
            positive.contains(label) ? index : nil
        }
        if exactMatches.count == 1 {
            return exactMatches[0]
        }
        if exactMatches.count > 1 {
            return nil
        }

        let tokenMatches = normalizedOptions.enumerated().compactMap { index, label -> Int? in
            let tokens = Set(label.split(separator: " ").map(String.init))
            guard !tokens.isDisjoint(with: positive) else { return nil }
            guard tokens.isDisjoint(with: opposite) else { return nil }
            if positive == affirmativeFamily && !tokens.isDisjoint(with: negationModifiers) {
                return nil
            }
            return index
        }
        if tokenMatches.count == 1 {
            return tokenMatches[0]
        }
        if tokenMatches.count > 1 {
            return nil
        }

        if normalizedOptions.count == 2 {
            return twoOptionFallbackIndex
        }
        return nil
    }

    static func riskRank(for kind: String) -> Int {
        switch kind.lowercased() {
        case "permission": return 0
        case "approval": return 1
        case "question": return 2
        default: return 3
        }
    }

    static func sortDecisions(_ decisions: [CarPlayDecision]) -> [CarPlayDecision] {
        decisions.sorted { lhs, rhs in
            let lRank = riskRank(for: lhs.kind)
            let rRank = riskRank(for: rhs.kind)
            if lRank != rRank { return lRank < rRank }
            let titleOrder = lhs.title.localizedCaseInsensitiveCompare(rhs.title)
            if titleOrder != .orderedSame { return titleOrder == .orderedAscending }
            return lhs.sessionRef < rhs.sessionRef
        }
    }

    static func formatPromptSpeech(
        title: String,
        question: String,
        command: String?,
        locale: String = "en-US"
    ) -> String {
        let strings = CarPlayLocalizedStrings.forIdentifier(locale)
        var parts: [String] = []
        let cleanTitle = title.trimmingCharacters(in: .whitespacesAndNewlines)
        if !cleanTitle.isEmpty {
            parts.append(ensureSentenceEnding(cleanTitle))
        }
        let cleanQuestion = question.trimmingCharacters(in: .whitespacesAndNewlines)
        if let command {
            let cleanCommand = command.trimmingCharacters(in: .whitespacesAndNewlines)
            if !cleanCommand.isEmpty && !cleanQuestion.contains(cleanCommand) {
                parts.append(ensureSentenceEnding("\(strings.commandPrefix) \(cleanCommand)"))
            }
        }
        if !cleanQuestion.isEmpty {
            parts.append(ensureSentenceEnding(cleanQuestion))
        }
        return parts.joined(separator: " ")
    }

    static func capSpokenReply(
        _ text: String,
        maxSentences: Int = 2,
        maxChars: Int = 140,
        locale: String = "en-US"
    ) -> String {
        let collapsed = text
            .split(whereSeparator: { $0.isWhitespace || $0.isNewline })
            .joined(separator: " ")
            .trimmingCharacters(in: .whitespacesAndNewlines)
        guard !collapsed.isEmpty else { return "" }

        let sentences = splitSentences(collapsed)
        if sentences.count <= maxSentences && collapsed.count <= maxChars {
            return collapsed
        }

        let candidate = sentences.prefix(maxSentences).joined(separator: " ")
        let suffix = CarPlayLocalizedStrings.forIdentifier(locale).moreOnPhoneSuffix
        let separator = " "
        let budget = max(0, maxChars - suffix.count - separator.count)

        if candidate.count <= budget {
            let excerpt = ensureSentenceEnding(candidate)
            if excerpt.count + separator.count + suffix.count <= maxChars {
                return "\(excerpt)\(separator)\(suffix)"
            }
        }
        let trimmed = truncateAtWordBoundary(candidate, limit: max(0, budget - 1))
        if trimmed.isEmpty {
            return suffix
        }
        return "\(ensureSentenceEnding(trimmed))\(separator)\(suffix)"
    }

    private static func ensureSentenceEnding(_ s: String) -> String {
        guard let last = s.last else { return s }
        if last == "." || last == "?" || last == "!" { return s }
        return s + "."
    }

    private static func splitSentences(_ text: String) -> [String] {
        var sentences: [String] = []
        var current = ""
        let chars = Array(text)
        var i = 0
        while i < chars.count {
            let ch = chars[i]
            current.append(ch)
            let isTerminator = (ch == "." || ch == "!" || ch == "?")
            let nextIsBoundary = (i + 1 == chars.count) || chars[i + 1].isWhitespace
            if isTerminator && nextIsBoundary {
                let piece = current.trimmingCharacters(in: .whitespacesAndNewlines)
                if !piece.isEmpty { sentences.append(piece) }
                current = ""
            }
            i += 1
        }
        let remainder = current.trimmingCharacters(in: .whitespacesAndNewlines)
        if !remainder.isEmpty { sentences.append(remainder) }
        return sentences
    }

    private static func truncateAtWordBoundary(_ text: String, limit: Int) -> String {
        guard limit > 0 else { return "" }
        if text.count <= limit { return text }
        let prefix = String(text.prefix(limit))
        let nextIndex = text.index(text.startIndex, offsetBy: limit)
        let cut: String
        if nextIndex < text.endIndex && !text[nextIndex].isWhitespace,
           let lastSpace = prefix.lastIndex(where: { $0.isWhitespace }) {
            cut = String(prefix[..<lastSpace])
        } else {
            cut = prefix
        }
        return cut.trimmingCharacters(in: CharacterSet.whitespacesAndNewlines.union(CharacterSet(charactersIn: ",;:")))
    }
}
