import Foundation

/// How the phone is currently connected to the supervisor host for CarPlay.
enum CarPlayConnectionMode: String, Codable, Equatable, Sendable {
    case direct
    case account
    case none
}

/// Structured errors returned by the Rust CarPlay FFI bridge (`ferryx_car_*`).
enum CarPlayBridgeError: Error, Equatable, Sendable {
    case notSignedIn
    case notPermitted
    case machineKeyChanged
    case stale
    case standby(holderLabel: String?)
    case invalidOption
    case unreachable
    case bridgeFailure(code: String?, message: String?)

    /// Normalizes snake_case, camelCase, or SCREAMING_SNAKE_CASE error codes from the bridge.
    static func from(
        errorCode: String?,
        errorMessage: String? = nil,
        holderLabel: String? = nil
    ) -> CarPlayBridgeError {
        let normalized = (errorCode ?? "")
            .lowercased()
            .filter { $0.isLetter || $0.isNumber }
        switch normalized {
        case "notsignedin", "unauthenticated", "signedout", "nocredentials":
            return .notSignedIn
        case "notpermitted", "unauthorized", "forbidden", "invalidtoken", "tokenrevoked", "revoked":
            return .notPermitted
        case "machinekeychanged", "hostkeychanged", "keymismatch", "pinmismatch":
            return .machineKeyChanged
        case "stale", "conflict", "promptstale", "decisionstale":
            return .stale
        case "standby", "supervisorstandby":
            let cleanLabel = holderLabel?.trimmingCharacters(in: .whitespacesAndNewlines)
            return .standby(holderLabel: cleanLabel?.isEmpty == false ? cleanLabel : nil)
        case "invalidoption", "badoption", "outofrange", "unprocessableentity", "badrequest":
            return .invalidOption
        case "unreachable", "offline", "timeout", "networkerror", "connectionfailed",
             "hostunreachable", "gatewayunreachable":
            return .unreachable
        default:
            return .bridgeFailure(code: errorCode, message: errorMessage)
        }
    }
}

/// Result of `ferryx_car_status()`.
struct CarPlayBridgeStatus: Equatable, Sendable {
    let signedIn: Bool
    let mode: CarPlayConnectionMode
    let hostLabel: String?
    let liveAvailable: Bool
    let liveProvider: String?
    let pendingDecisionCount: Int
    let errorCode: String?
    let errorMessage: String?

    init(
        signedIn: Bool,
        mode: CarPlayConnectionMode,
        hostLabel: String? = nil,
        liveAvailable: Bool = false,
        liveProvider: String? = nil,
        pendingDecisionCount: Int = 0,
        errorCode: String? = nil,
        errorMessage: String? = nil
    ) {
        self.signedIn = signedIn
        self.mode = mode
        self.hostLabel = hostLabel
        self.liveAvailable = liveAvailable
        self.liveProvider = liveProvider
        self.pendingDecisionCount = pendingDecisionCount
        self.errorCode = errorCode
        self.errorMessage = errorMessage
    }

    static let unreachableFallback = CarPlayBridgeStatus(
        signedIn: false,
        mode: .none,
        hostLabel: nil,
        liveAvailable: false,
        liveProvider: nil,
        pendingDecisionCount: 0,
        errorCode: "unreachable",
        errorMessage: nil
    )
}

extension CarPlayBridgeStatus: Codable {
    enum CodingKeys: String, CodingKey {
        case signedIn
        case mode
        case hostLabel
        case liveAvailable
        case liveProvider
        case pendingDecisionCount
        case errorCode
        case errorMessage
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.signedIn = try container.decodeIfPresent(Bool.self, forKey: .signedIn) ?? false
        let rawMode = try container.decodeIfPresent(String.self, forKey: .mode) ?? "none"
        self.mode = CarPlayConnectionMode(rawValue: rawMode.lowercased()) ?? .none
        let rawHost = try container.decodeIfPresent(String.self, forKey: .hostLabel)?
            .trimmingCharacters(in: .whitespacesAndNewlines)
        self.hostLabel = rawHost?.isEmpty == false ? rawHost : nil
        self.liveAvailable = try container.decodeIfPresent(Bool.self, forKey: .liveAvailable) ?? false
        let rawProvider = try container.decodeIfPresent(String.self, forKey: .liveProvider)?
            .trimmingCharacters(in: .whitespacesAndNewlines)
        self.liveProvider = rawProvider?.isEmpty == false ? rawProvider : nil
        self.pendingDecisionCount = max(0, try container.decodeIfPresent(Int.self, forKey: .pendingDecisionCount) ?? 0)
        let rawErrorCode = try container.decodeIfPresent(String.self, forKey: .errorCode)?
            .trimmingCharacters(in: .whitespacesAndNewlines)
        self.errorCode = rawErrorCode?.isEmpty == false ? rawErrorCode : nil
        let rawErrorMessage = try container.decodeIfPresent(String.self, forKey: .errorMessage)?
            .trimmingCharacters(in: .whitespacesAndNewlines)
        self.errorMessage = rawErrorMessage?.isEmpty == false ? rawErrorMessage : nil
    }
}

struct CarPlayTurnRequest: Encodable, Equatable, Sendable {
    let prompt: String
    let requestId: String
    let threadTitle: String
    let locale: String
    let mentions: [String]
}

struct CarPlayTurnResponse: Decodable, Equatable, Sendable {
    let ok: Bool
    let status: String?
    let reply: String?
    let errorCode: String?
    let holderLabel: String?
    let errorMessage: String?
}

struct CarPlayDecisionsResponse: Decodable, Equatable, Sendable {
    let ok: Bool
    let decisions: [CarPlayDecision]
    let errorCode: String?
    let errorMessage: String?

    enum CodingKeys: String, CodingKey {
        case ok, decisions, errorCode, errorMessage
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.ok = try container.decodeIfPresent(Bool.self, forKey: .ok) ?? false
        self.decisions = try container.decodeIfPresent([CarPlayDecision].self, forKey: .decisions) ?? []
        self.errorCode = try container.decodeIfPresent(String.self, forKey: .errorCode)
        self.errorMessage = try container.decodeIfPresent(String.self, forKey: .errorMessage)
    }
}

struct CarPlayAnswerDecisionRequest: Encodable, Equatable, Sendable {
    let sessionRef: String
    let promptId: String
    let screenRevision: String?
    let optionIndex: Int

    enum CodingKeys: String, CodingKey {
        case sessionRef, promptId, screenRevision, optionIndex
    }

    func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        try container.encode(sessionRef, forKey: .sessionRef)
        try container.encode(promptId, forKey: .promptId)
        try container.encode(screenRevision, forKey: .screenRevision)
        try container.encode(optionIndex, forKey: .optionIndex)
    }
}

struct CarPlaySimpleResponse: Decodable, Equatable, Sendable {
    let ok: Bool
    let errorCode: String?
    let errorMessage: String?
}

struct CarPlayLiveStartRequest: Encodable, Equatable, Sendable {
    let provider: String
    let locale: String
    let threadTitle: String
    let includePendingDecisions: Bool
}

struct CarPlayLiveStartResponse: Decodable, Equatable, Sendable {
    let ok: Bool
    let sessionId: String?
    let provider: String?
    let sampleRateInHz: Int?
    let sampleRateOutHz: Int?
    let pendingDecisionCount: Int?
    let errorCode: String?
    let errorMessage: String?
}

struct CarPlayLiveSessionInfo: Equatable, Sendable {
    let sessionId: String
    let provider: String?
    let sampleRateInHz: Int
    let sampleRateOutHz: Int
    let pendingDecisionCount: Int
}

enum CarPlayLiveState: String, Codable, Equatable, Sendable {
    case listening
    case thinking
    case speaking
    case waiting
}

enum CarPlayCaptionRole: String, Codable, Equatable, Sendable {
    case user
    case assistant
}

/// Server events pushed to `ferryx_car_live_start`'s `on_event` JSON callback.
enum CarPlayLiveEvent: Equatable, Sendable {
    case ready(
        sessionId: String,
        provider: String,
        sampleRateInHz: Int,
        sampleRateOutHz: Int,
        pendingDecisionCount: Int
    )
    case stateChanged(CarPlayLiveState)
    case captionDelta(role: CarPlayCaptionRole, itemId: String, delta: String)
    case captionDone(role: CarPlayCaptionRole, itemId: String, text: String)
    case bargeInAck
    case toolStatus(name: String, summary: String)
    case decisionResolved(sessionRef: String, promptId: String, optionIndex: Int)
    case error(code: String, message: String)
    case closed(reason: String)
}

extension CarPlayLiveEvent: Decodable {
    private enum CodingKeys: String, CodingKey {
        case type
        case sessionId
        case provider
        case sampleRateInHz
        case sampleRateOutHz
        case pendingDecisionCount
        case state
        case role
        case itemId
        case delta
        case text
        case name
        case summary
        case sessionRef
        case promptId
        case optionIndex
        case code
        case message
        case reason
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let type = try container.decode(String.self, forKey: .type)
        switch type {
        case "ready":
            let sessionId = try container.decode(String.self, forKey: .sessionId)
            let provider = try container.decodeIfPresent(String.self, forKey: .provider) ?? "auto"
            let sampleRateInHz = try container.decodeIfPresent(Int.self, forKey: .sampleRateInHz) ?? 16_000
            let sampleRateOutHz = try container.decodeIfPresent(Int.self, forKey: .sampleRateOutHz) ?? 24_000
            let pendingDecisionCount = max(
                0,
                try container.decodeIfPresent(Int.self, forKey: .pendingDecisionCount) ?? 0
            )
            self = .ready(
                sessionId: sessionId,
                provider: provider,
                sampleRateInHz: sampleRateInHz,
                sampleRateOutHz: sampleRateOutHz,
                pendingDecisionCount: pendingDecisionCount
            )
        case "state_changed":
            let state = try container.decode(CarPlayLiveState.self, forKey: .state)
            self = .stateChanged(state)
        case "caption_delta":
            let role = try container.decode(CarPlayCaptionRole.self, forKey: .role)
            let itemId = try container.decodeIfPresent(String.self, forKey: .itemId) ?? ""
            let delta = try container.decodeIfPresent(String.self, forKey: .delta) ?? ""
            self = .captionDelta(role: role, itemId: itemId, delta: delta)
        case "caption_done":
            let role = try container.decode(CarPlayCaptionRole.self, forKey: .role)
            let itemId = try container.decodeIfPresent(String.self, forKey: .itemId) ?? ""
            let text = try container.decodeIfPresent(String.self, forKey: .text) ?? ""
            self = .captionDone(role: role, itemId: itemId, text: text)
        case "barge_in_ack":
            self = .bargeInAck
        case "tool_status":
            let name = try container.decodeIfPresent(String.self, forKey: .name) ?? ""
            let summary = try container.decodeIfPresent(String.self, forKey: .summary) ?? ""
            self = .toolStatus(name: name, summary: summary)
        case "decision_resolved":
            let sessionRef = try container.decode(String.self, forKey: .sessionRef)
            let promptId = try container.decode(String.self, forKey: .promptId)
            let optionIndex = try container.decode(Int.self, forKey: .optionIndex)
            self = .decisionResolved(
                sessionRef: sessionRef,
                promptId: promptId,
                optionIndex: optionIndex
            )
        case "error":
            let code = try container.decodeIfPresent(String.self, forKey: .code) ?? "unknown"
            let message = try container.decodeIfPresent(String.self, forKey: .message) ?? ""
            self = .error(code: code, message: message)
        case "closed":
            let reason = try container.decodeIfPresent(String.self, forKey: .reason) ?? "closed"
            self = .closed(reason: reason)
        default:
            throw DecodingError.dataCorruptedError(
                forKey: .type,
                in: container,
                debugDescription: "Unknown live voice event type: \(type)"
            )
        }
    }
}

/// Pure JSON codecs for the CarPlay Rust bridge so all wire contracts run under macOS `swiftc`.
enum CarPlayBridgeCodec {
    static let defaultSampleRateInHz = 16_000
    static let defaultSampleRateOutHz = 24_000
    static let defaultThreadTitle = "Car"

    static func decodeStatus(from data: Data) -> CarPlayBridgeStatus {
        (try? JSONDecoder().decode(CarPlayBridgeStatus.self, from: data)) ?? .unreachableFallback
    }

    static func encodeTurnRequest(
        prompt: String,
        requestId: String,
        threadTitle: String = defaultThreadTitle,
        locale: String,
        mentions: [String]
    ) throws -> Data {
        let payload = CarPlayTurnRequest(
            prompt: prompt,
            requestId: requestId,
            threadTitle: threadTitle,
            locale: locale,
            mentions: mentions
        )
        return try JSONEncoder().encode(payload)
    }

    static func decodeTurnOutcome(from data: Data) throws -> CarPlayChatOutcome {
        guard let response = try? JSONDecoder().decode(CarPlayTurnResponse.self, from: data) else {
            throw CarPlayBridgeError.unreachable
        }
        if response.ok {
            switch response.status?.lowercased() {
            case "completed":
                return .reply(response.reply ?? "")
            case "queued":
                return .queued
            case "running":
                return .running
            case "error":
                return .failed
            default:
                if let reply = response.reply {
                    return .reply(reply)
                }
                return .failed
            }
        }
        if response.errorCode == nil, response.status?.lowercased() == "error" {
            return .failed
        }
        throw CarPlayBridgeError.from(
            errorCode: response.errorCode,
            errorMessage: response.errorMessage,
            holderLabel: response.holderLabel
        )
    }

    static func decodeDecisions(from data: Data) throws -> [CarPlayDecision] {
        guard let response = try? JSONDecoder().decode(CarPlayDecisionsResponse.self, from: data) else {
            throw CarPlayBridgeError.unreachable
        }
        guard response.ok else {
            throw CarPlayBridgeError.from(
                errorCode: response.errorCode,
                errorMessage: response.errorMessage
            )
        }
        return response.decisions
    }

    static func encodeAnswerDecisionRequest(
        sessionRef: String,
        promptId: String,
        screenRevision: String?,
        optionIndex: Int
    ) throws -> Data {
        let payload = CarPlayAnswerDecisionRequest(
            sessionRef: sessionRef,
            promptId: promptId,
            screenRevision: screenRevision,
            optionIndex: optionIndex
        )
        return try JSONEncoder().encode(payload)
    }

    static func decodeSimpleResponse(from data: Data) throws {
        guard let response = try? JSONDecoder().decode(CarPlaySimpleResponse.self, from: data) else {
            throw CarPlayBridgeError.unreachable
        }
        guard response.ok else {
            throw CarPlayBridgeError.from(
                errorCode: response.errorCode,
                errorMessage: response.errorMessage
            )
        }
    }

    static func encodeLiveStartRequest(
        provider: String = "auto",
        locale: String,
        threadTitle: String = defaultThreadTitle,
        includePendingDecisions: Bool = true
    ) throws -> Data {
        let payload = CarPlayLiveStartRequest(
            provider: provider,
            locale: locale,
            threadTitle: threadTitle,
            includePendingDecisions: includePendingDecisions
        )
        return try JSONEncoder().encode(payload)
    }

    static func decodeLiveStart(from data: Data) throws -> CarPlayLiveSessionInfo {
        guard let response = try? JSONDecoder().decode(CarPlayLiveStartResponse.self, from: data) else {
            throw CarPlayBridgeError.unreachable
        }
        guard response.ok,
              let sessionId = response.sessionId?.trimmingCharacters(in: .whitespacesAndNewlines),
              !sessionId.isEmpty
        else {
            throw CarPlayBridgeError.from(
                errorCode: response.errorCode,
                errorMessage: response.errorMessage
            )
        }
        return CarPlayLiveSessionInfo(
            sessionId: sessionId,
            provider: response.provider,
            sampleRateInHz: response.sampleRateInHz ?? defaultSampleRateInHz,
            sampleRateOutHz: response.sampleRateOutHz ?? defaultSampleRateOutHz,
            pendingDecisionCount: max(0, response.pendingDecisionCount ?? 0)
        )
    }

    static func decodeLiveEvent(from data: Data) throws -> CarPlayLiveEvent {
        try JSONDecoder().decode(CarPlayLiveEvent.self, from: data)
    }
}

/// Transport abstraction backed by the Rust `car_bridge` C FFI on iOS and mockable in tests.
protocol CarPlaySupervisorTransport: Sendable {
    func status() async -> CarPlayBridgeStatus
    func sendTurn(
        prompt: String,
        requestId: String,
        threadTitle: String,
        locale: String,
        mentions: [String]
    ) async throws -> CarPlayChatOutcome
    func listDecisions() async throws -> [CarPlayDecision]
    func answerDecision(
        sessionRef: String,
        promptId: String,
        screenRevision: String?,
        optionIndex: Int
    ) async throws
    func startLive(
        provider: String,
        locale: String,
        threadTitle: String,
        includePendingDecisions: Bool,
        onEvent: @escaping @Sendable (CarPlayLiveEvent) -> Void,
        onPcm: @escaping @Sendable (Data) -> Void
    ) async throws -> CarPlayLiveSessionInfo
    func pushLivePcm(sessionId: String, pcm: Data) -> Bool
    func bargeInLive(sessionId: String) -> Bool
    func stopLive(sessionId: String)
}

/// Thread-safe callback holder referenced via opaque numeric handles across the C FFI boundary.
///
/// Using an opaque handle mapped through a locked registry guarantees that late Rust callbacks
/// firing after `stopLive` or `.closed` can never dereference a freed `Unmanaged` pointer.
final class CarPlayLiveCallbackBox: @unchecked Sendable {
    private let lock = NSLock()
    private var silenced = false
    private var onEvent: (@Sendable (CarPlayLiveEvent) -> Void)?
    private var onPcm: (@Sendable (Data) -> Void)?

    init(
        onEvent: @escaping @Sendable (CarPlayLiveEvent) -> Void,
        onPcm: @escaping @Sendable (Data) -> Void
    ) {
        self.onEvent = onEvent
        self.onPcm = onPcm
    }

    func deliverEvent(_ event: CarPlayLiveEvent) {
        let handler: (@Sendable (CarPlayLiveEvent) -> Void)?
        lock.lock()
        handler = silenced ? nil : onEvent
        lock.unlock()
        handler?(event)
    }

    func deliverPcm(_ data: Data) {
        let handler: (@Sendable (Data) -> Void)?
        lock.lock()
        handler = silenced ? nil : onPcm
        lock.unlock()
        handler?(data)
    }

    func silence() {
        lock.lock()
        silenced = true
        onEvent = nil
        onPcm = nil
        lock.unlock()
    }
}

final class CarPlayLiveCallbackRegistry: @unchecked Sendable {
    static let shared = CarPlayLiveCallbackRegistry()

    private let lock = NSLock()
    private var nextHandle: UInt = 1
    private var boxesByHandle: [UInt: CarPlayLiveCallbackBox] = [:]
    private var handleBySessionId: [String: UInt] = [:]

    init() {}

    func register(
        onEvent: @escaping @Sendable (CarPlayLiveEvent) -> Void,
        onPcm: @escaping @Sendable (Data) -> Void
    ) -> (handle: UInt, context: UnsafeMutableRawPointer) {
        let box = CarPlayLiveCallbackBox(onEvent: onEvent, onPcm: onPcm)
        lock.lock()
        // Multiply by 8 so the opaque bit pattern stays non-zero and word-aligned.
        let handle = nextHandle &* 8
        nextHandle &+= 1
        if nextHandle == 0 { nextHandle = 1 }
        boxesByHandle[handle] = box
        lock.unlock()
        return (handle, UnsafeMutableRawPointer(bitPattern: handle)!)
    }

    func bind(sessionId: String, handle: UInt) {
        lock.lock()
        if boxesByHandle[handle] != nil {
            handleBySessionId[sessionId] = handle
        }
        lock.unlock()
    }

    func lookup(context: UnsafeMutableRawPointer?) -> (UInt, CarPlayLiveCallbackBox)? {
        guard let context else { return nil }
        let handle = UInt(bitPattern: context)
        lock.lock()
        let box = boxesByHandle[handle]
        lock.unlock()
        guard let box else { return nil }
        return (handle, box)
    }

    @discardableResult
    func silence(sessionId: String) -> UInt? {
        lock.lock()
        let handle = handleBySessionId[sessionId]
        let box = handle.flatMap { boxesByHandle[$0] }
        lock.unlock()
        box?.silence()
        return handle
    }

    func unregister(handle: UInt) {
        lock.lock()
        let box = boxesByHandle.removeValue(forKey: handle)
        if let pair = handleBySessionId.first(where: { $0.value == handle }) {
            handleBySessionId.removeValue(forKey: pair.key)
        }
        lock.unlock()
        box?.silence()
    }

    func unregister(sessionId: String) {
        lock.lock()
        let handle = handleBySessionId.removeValue(forKey: sessionId)
        let box = handle.flatMap { boxesByHandle.removeValue(forKey: $0) }
        lock.unlock()
        box?.silence()
    }

    var activeCount: Int {
        lock.lock()
        defer { lock.unlock() }
        return boxesByHandle.count
    }
}

#if os(iOS)
private typealias FerryxCarLiveEventCallback = @convention(c) (
    UnsafeMutableRawPointer?,
    UnsafePointer<CChar>?
) -> Void

private typealias FerryxCarLivePcmCallback = @convention(c) (
    UnsafeMutableRawPointer?,
    UnsafePointer<UInt8>?,
    Int
) -> Void

@_silgen_name("ferryx_car_status")
private func ferryx_car_status() -> UnsafeMutablePointer<CChar>?

@_silgen_name("ferryx_car_send_turn")
private func ferryx_car_send_turn(_ reqJson: UnsafePointer<CChar>) -> UnsafeMutablePointer<CChar>?

@_silgen_name("ferryx_car_list_decisions")
private func ferryx_car_list_decisions() -> UnsafeMutablePointer<CChar>?

@_silgen_name("ferryx_car_answer_decision")
private func ferryx_car_answer_decision(_ reqJson: UnsafePointer<CChar>) -> UnsafeMutablePointer<CChar>?

@_silgen_name("ferryx_car_live_start")
private func ferryx_car_live_start(
    _ reqJson: UnsafePointer<CChar>,
    _ onEvent: FerryxCarLiveEventCallback,
    _ onPcm: FerryxCarLivePcmCallback,
    _ ctx: UnsafeMutableRawPointer?
) -> UnsafeMutablePointer<CChar>?

@_silgen_name("ferryx_car_live_push_pcm")
private func ferryx_car_live_push_pcm(
    _ sessionId: UnsafePointer<CChar>,
    _ pcm: UnsafePointer<UInt8>,
    _ len: Int
) -> Int32

@_silgen_name("ferryx_car_live_barge_in")
private func ferryx_car_live_barge_in(_ sessionId: UnsafePointer<CChar>) -> Int32

@_silgen_name("ferryx_car_live_stop")
private func ferryx_car_live_stop(_ sessionId: UnsafePointer<CChar>) -> Int32

@_silgen_name("ferryx_car_free_string")
private func ferryx_car_free_string(_ ptr: UnsafeMutablePointer<CChar>?)

private func ferryxCarLiveEventTrampoline(
    ctx: UnsafeMutableRawPointer?,
    eventJson: UnsafePointer<CChar>?
) {
    guard let eventJson,
          let (handle, box) = CarPlayLiveCallbackRegistry.shared.lookup(context: ctx)
    else {
        return
    }
    let data = Data(String(cString: eventJson).utf8)
    guard let event = try? CarPlayBridgeCodec.decodeLiveEvent(from: data) else {
        return
    }
    box.deliverEvent(event)
    if case .closed = event {
        CarPlayLiveCallbackRegistry.shared.unregister(handle: handle)
    }
}

private func ferryxCarLivePcmTrampoline(
    ctx: UnsafeMutableRawPointer?,
    pcm: UnsafePointer<UInt8>?,
    len: Int
) {
    guard let pcm, len > 0,
          let (_, box) = CarPlayLiveCallbackRegistry.shared.lookup(context: ctx)
    else {
        return
    }
    let data = Data(bytes: pcm, count: len)
    box.deliverPcm(data)
}

/// iOS transport backed by `mobile/src-tauri/src/car_bridge/ffi_ios.rs`.
///
/// Blocking FFI calls run off the main actor via `Task.detached`.
final class RustCarPlayTransport: CarPlaySupervisorTransport, @unchecked Sendable {
    init() {}

    private static func takeOwnedData(_ ptr: UnsafeMutablePointer<CChar>?) -> Data? {
        guard let ptr else { return nil }
        defer { ferryx_car_free_string(ptr) }
        return Data(String(cString: ptr).utf8)
    }

    private static func utf8String(_ data: Data) -> String {
        String(decoding: data, as: UTF8.self)
    }

    func status() async -> CarPlayBridgeStatus {
        await Task.detached(priority: .userInitiated) {
            guard let data = Self.takeOwnedData(ferryx_car_status()) else {
                return .unreachableFallback
            }
            return CarPlayBridgeCodec.decodeStatus(from: data)
        }.value
    }

    func sendTurn(
        prompt: String,
        requestId: String,
        threadTitle: String = CarPlayBridgeCodec.defaultThreadTitle,
        locale: String,
        mentions: [String]
    ) async throws -> CarPlayChatOutcome {
        let reqData = try CarPlayBridgeCodec.encodeTurnRequest(
            prompt: prompt,
            requestId: requestId,
            threadTitle: threadTitle,
            locale: locale,
            mentions: mentions
        )
        let reqString = Self.utf8String(reqData)
        return try await Task.detached(priority: .userInitiated) {
            guard let responseData = reqString.withCString({ Self.takeOwnedData(ferryx_car_send_turn($0)) }) else {
                throw CarPlayBridgeError.unreachable
            }
            return try CarPlayBridgeCodec.decodeTurnOutcome(from: responseData)
        }.value
    }

    func listDecisions() async throws -> [CarPlayDecision] {
        try await Task.detached(priority: .userInitiated) {
            guard let responseData = Self.takeOwnedData(ferryx_car_list_decisions()) else {
                throw CarPlayBridgeError.unreachable
            }
            return try CarPlayBridgeCodec.decodeDecisions(from: responseData)
        }.value
    }

    func answerDecision(
        sessionRef: String,
        promptId: String,
        screenRevision: String?,
        optionIndex: Int
    ) async throws {
        let reqData = try CarPlayBridgeCodec.encodeAnswerDecisionRequest(
            sessionRef: sessionRef,
            promptId: promptId,
            screenRevision: screenRevision,
            optionIndex: optionIndex
        )
        let reqString = Self.utf8String(reqData)
        try await Task.detached(priority: .userInitiated) {
            guard let responseData = reqString.withCString({ Self.takeOwnedData(ferryx_car_answer_decision($0)) }) else {
                throw CarPlayBridgeError.unreachable
            }
            try CarPlayBridgeCodec.decodeSimpleResponse(from: responseData)
        }.value
    }

    func startLive(
        provider: String = "auto",
        locale: String,
        threadTitle: String = CarPlayBridgeCodec.defaultThreadTitle,
        includePendingDecisions: Bool = true,
        onEvent: @escaping @Sendable (CarPlayLiveEvent) -> Void,
        onPcm: @escaping @Sendable (Data) -> Void
    ) async throws -> CarPlayLiveSessionInfo {
        let reqData = try CarPlayBridgeCodec.encodeLiveStartRequest(
            provider: provider,
            locale: locale,
            threadTitle: threadTitle,
            includePendingDecisions: includePendingDecisions
        )
        let reqString = Self.utf8String(reqData)
        let (handle, context) = CarPlayLiveCallbackRegistry.shared.register(
            onEvent: onEvent,
            onPcm: onPcm
        )
        do {
            let info = try await Task.detached(priority: .userInitiated) {
                guard let responseData = reqString.withCString({
                    Self.takeOwnedData(
                        ferryx_car_live_start(
                            $0,
                            ferryxCarLiveEventTrampoline,
                            ferryxCarLivePcmTrampoline,
                            context
                        )
                    )
                }) else {
                    throw CarPlayBridgeError.unreachable
                }
                return try CarPlayBridgeCodec.decodeLiveStart(from: responseData)
            }.value
            CarPlayLiveCallbackRegistry.shared.bind(sessionId: info.sessionId, handle: handle)
            return info
        } catch {
            CarPlayLiveCallbackRegistry.shared.unregister(handle: handle)
            throw error
        }
    }

    func pushLivePcm(sessionId: String, pcm: Data) -> Bool {
        guard !pcm.isEmpty else { return true }
        return pcm.withUnsafeBytes { rawBuffer -> Bool in
            guard let base = rawBuffer.baseAddress?.assumingMemoryBound(to: UInt8.self) else {
                return false
            }
            let rc = sessionId.withCString { sid in
                ferryx_car_live_push_pcm(sid, base, rawBuffer.count)
            }
            return rc == 0
        }
    }

    func bargeInLive(sessionId: String) -> Bool {
        let rc = sessionId.withCString { ferryx_car_live_barge_in($0) }
        return rc == 0
    }

    func stopLive(sessionId: String) {
        let handle = CarPlayLiveCallbackRegistry.shared.silence(sessionId: sessionId)
        Task.detached(priority: .utility) {
            _ = sessionId.withCString { ferryx_car_live_stop($0) }
            if let handle {
                CarPlayLiveCallbackRegistry.shared.unregister(handle: handle)
            } else {
                CarPlayLiveCallbackRegistry.shared.unregister(sessionId: sessionId)
            }
        }
    }
}
#endif
