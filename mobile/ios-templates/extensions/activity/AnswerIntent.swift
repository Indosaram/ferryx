import Foundation

#if canImport(AppIntents)
import AppIntents

/// Approves a pending agent decision from a Live Activity.
/// Requires device authentication (`authenticationPolicy = .requiresAuthentication`).
@available(iOS 17.0, *)
public struct FerryxAllowIntent: LiveActivityIntent {
    public static var title: LocalizedStringResource = "Allow Agent Action"
    public static var description = IntentDescription("Approve a pending Ferryx agent decision.")
    public static let authenticationPolicy: IntentAuthenticationPolicy = .requiresAuthentication
    public static var openAppWhenRun: Bool = false

    @Parameter(title: "Session ID")
    public var sessionId: String

    @Parameter(title: "Decision ID")
    public var decisionId: String

    public init() {
        self.sessionId = ""
        self.decisionId = ""
    }

    public init(sessionId: String, decisionId: String) {
        self.sessionId = sessionId
        self.decisionId = decisionId
    }

    public func perform() async throws -> some IntentResult {
        try IntentActionRecorder.record(
            action: "allow",
            sessionId: sessionId,
            decisionId: decisionId
        )
        return .result()
    }
}

/// Denies or cancels a pending agent decision from a Live Activity.
/// Always allowed without unlocking (`authenticationPolicy = .alwaysAllowed`) because
/// this intent performs denial/cancellation only and never approves work.
@available(iOS 17.0, *)
public struct FerryxDenyIntent: LiveActivityIntent {
    public static var title: LocalizedStringResource = "Deny Agent Action"
    public static var description = IntentDescription("Deny or cancel a pending Ferryx agent decision.")
    public static let authenticationPolicy: IntentAuthenticationPolicy = .alwaysAllowed
    public static var openAppWhenRun: Bool = false

    @Parameter(title: "Session ID")
    public var sessionId: String

    @Parameter(title: "Decision ID")
    public var decisionId: String

    public init() {
        self.sessionId = ""
        self.decisionId = ""
    }

    public init(sessionId: String, decisionId: String) {
        self.sessionId = sessionId
        self.decisionId = decisionId
    }

    public func perform() async throws -> some IntentResult {
        try IntentActionRecorder.record(
            action: "deny",
            sessionId: sessionId,
            decisionId: decisionId
        )
        return .result()
    }
}

enum IntentActionRecorder {
    static func record(action: String, sessionId: String, decisionId: String) throws {
        guard let root = FileManager.default
            .containerURL(forSecurityApplicationGroupIdentifier: FerryxSharedConstants.appGroupIdentifier)
        else {
            return
        }
        let dir = root.appendingPathComponent(FerryxSharedConstants.intentActionsRelativePath, isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let payload: [String: String] = [
            "action": action,
            "session_id": sessionId,
            "decision_id": decisionId,
            "timestamp": ISO8601DateFormatter().string(from: Date()),
        ]
        let data = try JSONSerialization.data(withJSONObject: payload)
        let filename = "\(UUID().uuidString.lowercased()).json"
        let target = dir.appendingPathComponent(filename)
        try data.write(to: target, options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
    }
}
#endif
