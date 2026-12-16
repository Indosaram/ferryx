import Foundation

enum CarPlayPanelError: Error, Equatable {
    case notSignedIn
    case notPermitted
    case stale
    case badReply(Int)
    case unreachable
}

struct CarPlayPanelCredentials: Codable, Equatable {
    let baseURL: URL
    let token: String
}

enum CarPlayCredentials {
    static let fileName = "carplay-credentials.json"

    static var fileURL: URL? {
        guard let support = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first else { return nil }
        return support.appendingPathComponent("Ferryx", isDirectory: true).appendingPathComponent(fileName)
    }

    static func load() -> CarPlayPanelCredentials? {
        guard let url = fileURL, let data = try? Data(contentsOf: url) else { return nil }
        return try? JSONDecoder().decode(CarPlayPanelCredentials.self, from: data)
    }
}

struct CarPlayPanelSnapshot: Equatable {
    let decisions: [CarPlayDecision]
    let sessionTitles: [String: String]
}

protocol CarPlayPanelClient {
    func fetchPanel() async throws -> CarPlayPanelSnapshot
    func answer(sessionRef: String, promptId: String, screenRevision: String?, optionIndex: Int) async throws
    func converse(text: String, mentions: [String]) async throws -> String
}

private struct WirePanelSnapshot: Decodable {
    struct WirePendingPrompt: Decodable {
        let promptId: String
        let kind: String
        let question: String
        let command: String?
        let options: [String]
        let screenRevision: String?
    }

    struct WireEscalation: Decodable {
        let sessionRef: String
        let prompt: WirePendingPrompt
        let recommendedIndex: Int?
        let reason: String?
        let createdAtMs: Int64?
    }

    struct WireSession: Decodable {
        let sessionRef: String
        let title: String
    }

    let decisions: [WireEscalation]
    let sessions: [WireSession]
}

private struct DecisionAnswerPayload: Encodable {
    let promptId: String
    let screenRevision: String?
    let optionIndex: Int

    enum CodingKeys: String, CodingKey {
        case promptId, screenRevision, optionIndex
    }

    func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        try container.encode(promptId, forKey: .promptId)
        try container.encode(screenRevision, forKey: .screenRevision)
        try container.encode(optionIndex, forKey: .optionIndex)
    }
}

private struct CarPlayConverseReply: Decodable {
    struct Message: Decodable {
        let text: String
    }

    let reply: Message
}

struct HTTPCarPlayPanelClient: CarPlayPanelClient {
    let credentials: CarPlayPanelCredentials
    var session: URLSession = .shared

    private static let sessionRefAllowed = CharacterSet.urlPathAllowed.subtracting(
        CharacterSet(charactersIn: "/:?#[]@!$&'()*+,;=%")
    )

    static func encodeSessionRef(_ sessionRef: String) -> String {
        sessionRef.addingPercentEncoding(withAllowedCharacters: sessionRefAllowed) ?? sessionRef
    }

    static func decodePanel(_ data: Data) throws -> CarPlayPanelSnapshot {
        let wire = try JSONDecoder().decode(WirePanelSnapshot.self, from: data)
        var titles: [String: String] = [:]
        for session in wire.sessions {
            titles[session.sessionRef] = session.title
        }
        let decisions = wire.decisions.map { escalation in
            let title = titles[escalation.sessionRef]?.trimmingCharacters(in: .whitespacesAndNewlines)
            let displayTitle = (title?.isEmpty == false) ? title! : escalation.sessionRef
            return CarPlayDecision(
                sessionRef: escalation.sessionRef,
                title: displayTitle,
                kind: escalation.prompt.kind,
                question: escalation.prompt.question,
                command: escalation.prompt.command,
                promptId: escalation.prompt.promptId,
                screenRevision: escalation.prompt.screenRevision,
                options: escalation.prompt.options
            )
        }
        return CarPlayPanelSnapshot(decisions: decisions, sessionTitles: titles)
    }

    private func makeRequest(percentEncodedRelativePath: String, method: String = "GET", body: Data? = nil) throws -> URLRequest {
        guard var components = URLComponents(url: credentials.baseURL, resolvingAgainstBaseURL: true) else {
            throw CarPlayPanelError.unreachable
        }
        let basePath = components.percentEncodedPath
        let trimmedBase = basePath.hasSuffix("/") ? String(basePath.dropLast()) : basePath
        let trimmedRel = percentEncodedRelativePath.hasPrefix("/")
            ? String(percentEncodedRelativePath.dropFirst())
            : percentEncodedRelativePath
        components.percentEncodedPath = "\(trimmedBase)/\(trimmedRel)"
        guard let url = components.url else {
            throw CarPlayPanelError.unreachable
        }
        var request = URLRequest(url: url)
        request.httpMethod = method
        request.setValue("Bearer \(credentials.token)", forHTTPHeaderField: "Authorization")
        if let body {
            request.httpBody = body
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        }
        return request
    }

    private func send(_ request: URLRequest) async throws -> (Int, Data) {
        do {
            let (data, response) = try await session.data(for: request)
            guard let http = response as? HTTPURLResponse else { throw CarPlayPanelError.unreachable }
            switch http.statusCode {
            case 200..<300: return (http.statusCode, data)
            case 401, 403: throw CarPlayPanelError.notPermitted
            case 409: throw CarPlayPanelError.stale
            default: throw CarPlayPanelError.badReply(http.statusCode)
            }
        } catch let error as CarPlayPanelError {
            throw error
        } catch {
            throw CarPlayPanelError.unreachable
        }
    }

    func fetchPanel() async throws -> CarPlayPanelSnapshot {
        let req = try makeRequest(percentEncodedRelativePath: "api/v1/supervisor/panel")
        let (status, payload) = try await send(req)
        do {
            return try Self.decodePanel(payload)
        } catch {
            throw CarPlayPanelError.badReply(status)
        }
    }

    func answer(sessionRef: String, promptId: String, screenRevision: String?, optionIndex: Int) async throws {
        let encodedRef = Self.encodeSessionRef(sessionRef)
        let payload = DecisionAnswerPayload(
            promptId: promptId,
            screenRevision: screenRevision,
            optionIndex: optionIndex
        )
        let body = try JSONEncoder().encode(payload)
        let req = try makeRequest(
            percentEncodedRelativePath: "api/v1/supervisor/decisions/\(encodedRef)/answer",
            method: "POST",
            body: body
        )
        _ = try await send(req)
    }

    func converse(text: String, mentions: [String] = []) async throws -> String {
        let body: [String: Any] = [
            "text": text,
            "mentions": mentions,
            "requestId": UUID().uuidString,
        ]
        let data = try JSONSerialization.data(withJSONObject: body)
        let req = try makeRequest(
            percentEncodedRelativePath: "api/v1/supervisor/converse",
            method: "POST",
            body: data
        )
        let (status, payload) = try await send(req)
        guard let decoded = try? JSONDecoder().decode(CarPlayConverseReply.self, from: payload) else {
            throw CarPlayPanelError.badReply(status)
        }
        return decoded.reply.text
    }
}
