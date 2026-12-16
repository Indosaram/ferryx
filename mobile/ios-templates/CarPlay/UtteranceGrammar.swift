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

struct CarPlayDecision: Equatable {
    let sessionRef: String
    let title: String
    let kind: String
    let question: String
    let command: String?
    let promptId: String
    let screenRevision: String?
    let options: [String]
}

enum UtteranceGrammar {
    static let repeatWords: Set<String> = ["again", "repeat"]
    static let skipWords: Set<String> = ["skip", "next", "not now"]
    static let stopWords: Set<String> = ["stop", "never mind", "nevermind"]

    static let affirmativeFamily: Set<String> = [
        "approve", "allow", "yes", "accept", "confirm", "proceed",
    ]
    static let negativeFamily: Set<String> = [
        "deny", "reject", "no", "decline", "refuse",
    ]
    private static let negationModifiers: Set<String> = [
        "not", "dont", "do", "never", "cannot", "cant",
    ]

    static let moreOnPhoneSuffix = "More on your phone."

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

    static func formatPromptSpeech(title: String, question: String, command: String?) -> String {
        var parts: [String] = []
        let cleanTitle = title.trimmingCharacters(in: .whitespacesAndNewlines)
        if !cleanTitle.isEmpty {
            parts.append(ensureSentenceEnding(cleanTitle))
        }
        let cleanQuestion = question.trimmingCharacters(in: .whitespacesAndNewlines)
        if let command {
            let cleanCommand = command.trimmingCharacters(in: .whitespacesAndNewlines)
            if !cleanCommand.isEmpty && !cleanQuestion.contains(cleanCommand) {
                parts.append(ensureSentenceEnding("Command: \(cleanCommand)"))
            }
        }
        if !cleanQuestion.isEmpty {
            parts.append(ensureSentenceEnding(cleanQuestion))
        }
        return parts.joined(separator: " ")
    }

    static func capSpokenReply(_ text: String, maxSentences: Int = 2, maxChars: Int = 140) -> String {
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
        let suffix = moreOnPhoneSuffix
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
