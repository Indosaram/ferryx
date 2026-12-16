import Foundation

enum CarPlayPanelError: Error, Equatable {
    case notSignedIn
    case notPermitted
    case stale
    case badReply(Int)
    case unreachable
    /// Only the lease holder answers this, and the car cannot reach it.
    case standby(holderLabel: String?)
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
    func converse(text: String, mentions: [String]) async throws -> CarPlayChatOutcome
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

private struct ChatStandby: Error {
    let refusal: CarPlayChatRefusal
}

private struct ChatThreadGone: Error {}

struct HTTPCarPlayPanelClient: CarPlayPanelClient {
    let credentials: CarPlayPanelCredentials
    var session: URLSession = .shared
    var defaults: UserDefaults = .standard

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
        let (status, data) = try await exchange(request)
        switch status {
        case 200..<300: return (status, data)
        case 401, 403: throw CarPlayPanelError.notPermitted
        case 409: throw CarPlayPanelError.stale
        default: throw CarPlayPanelError.badReply(status)
        }
    }

    /// One request whose every HTTP answer is returned; only a transport failure throws.
    private func exchange(_ request: URLRequest) async throws -> (Int, Data) {
        do {
            let (data, response) = try await session.data(for: request)
            guard let http = response as? HTTPURLResponse else { throw CarPlayPanelError.unreachable }
            return (http.statusCode, data)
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

    /// Sends `text` to the supervisor chat in the CarPlay thread under one `requestId`, so a
    /// resend after a lost answer never runs the harness twice. A route only the holder serves
    /// may answer `409 SUPERVISOR_STANDBY`; the send is retried once against the holder it names.
    func converse(text: String, mentions: [String] = []) async throws -> CarPlayChatOutcome {
        let requestId = UUID().uuidString.lowercased()
        do {
            return try await sendInCarPlayThread(text: text, mentions: mentions, requestId: requestId)
        } catch let standby as ChatStandby {
            guard let holderId = standby.refusal.holderMachineId,
                  let holderBase = CarPlayChat.holderBaseURL(credentials.baseURL, holderMachineId: holderId)
            else {
                throw CarPlayPanelError.standby(holderLabel: standby.refusal.holderLabel)
            }
            let holder = HTTPCarPlayPanelClient(
                credentials: CarPlayPanelCredentials(baseURL: holderBase, token: credentials.token),
                session: session,
                defaults: defaults
            )
            do {
                return try await holder.sendInCarPlayThread(text: text, mentions: mentions, requestId: requestId)
            } catch let again as ChatStandby {
                throw CarPlayPanelError.standby(holderLabel: again.refusal.holderLabel)
            }
        }
    }

    private func sendInCarPlayThread(text: String, mentions: [String], requestId: String) async throws -> CarPlayChatOutcome {
        let body = try CarPlayChat.turnBody(prompt: text, requestId: requestId, mentions: mentions)
        do {
            return try await sendTurn(threadId: try await chatThreadId(), body: body)
        } catch is ChatThreadGone {
            // The remembered thread was deleted: find or create it again, once. No turn ran.
            defaults.removeObject(forKey: threadIdKey)
            do {
                return try await sendTurn(threadId: try await chatThreadId(), body: body)
            } catch is ChatThreadGone {
                throw CarPlayPanelError.badReply(404)
            }
        }
    }

    private var threadIdKey: String {
        CarPlayChat.threadIdDefaultsPrefix + credentials.baseURL.absoluteString
    }

    /// The CarPlay thread: remembered, else the top-level thread with its title, else a new one.
    private func chatThreadId() async throws -> String {
        if let remembered = defaults.string(forKey: threadIdKey), !remembered.isEmpty {
            return remembered
        }
        let list = try makeRequest(
            percentEncodedRelativePath: "\(CarPlayChat.threadsPath)?\(CarPlayChat.threadListQuery)"
        )
        let (listStatus, listed) = try await chatExchange(list)
        if let found = CarPlayChat.carPlayThreadId(inList: listed) {
            defaults.set(found, forKey: threadIdKey)
            return found
        }
        guard listStatus == 200 else { throw CarPlayPanelError.badReply(listStatus) }
        let create = try makeRequest(
            percentEncodedRelativePath: CarPlayChat.threadsPath,
            method: "POST",
            body: try CarPlayChat.createThreadBody()
        )
        let (createStatus, created) = try await chatExchange(create)
        guard let threadId = CarPlayChat.createdThreadId(created) else {
            throw CarPlayPanelError.badReply(createStatus)
        }
        defaults.set(threadId, forKey: threadIdKey)
        return threadId
    }

    /// Sends one turn. An answer the relay lost is resent once with the same body (same
    /// `requestId`, so the holder still runs it at most once); lost again, the turn counts as running.
    private func sendTurn(threadId: String, body: Data, resendIfUnknown: Bool = true) async throws -> CarPlayChatOutcome {
        let request = try makeRequest(
            percentEncodedRelativePath: CarPlayChat.turnsPath(threadId: threadId),
            method: "POST",
            body: body
        )
        let (status, payload) = try await exchange(request)
        if let outcome = CarPlayChat.turnOutcome(status: status, body: payload) {
            return outcome
        }
        switch CarPlayChat.turnRefusal(code: CarPlayChat.refusal(payload)?.code) {
        case .running: return .running
        case .resend:
            guard resendIfUnknown else { return .running }
            return try await sendTurn(threadId: threadId, body: body, resendIfUnknown: false)
        case .threadGone: throw ChatThreadGone()
        case .error: throw chatError(status: status, payload: payload)
        }
    }

    /// A chat request whose `2xx` is returned; any other answer throws [`chatError`].
    private func chatExchange(_ request: URLRequest) async throws -> (Int, Data) {
        let (status, payload) = try await exchange(request)
        guard (200..<300).contains(status) else { throw chatError(status: status, payload: payload) }
        return (status, payload)
    }

    /// A standby refusal becomes [`ChatStandby`] (the caller may retry on the holder), every other
    /// refusal one of the panel's errors.
    private func chatError(status: Int, payload: Data) -> Error {
        if let refusal = CarPlayChat.refusal(payload), refusal.code == "SUPERVISOR_STANDBY" {
            return ChatStandby(refusal: refusal)
        }
        switch status {
        case 401, 403: return CarPlayPanelError.notPermitted
        default: return CarPlayPanelError.badReply(status)
        }
    }
}
