import Foundation

/// Errors the car surface can hit talking to the host.
enum CarPlayPanelError: Error, Equatable {
    /// No host or token is stored for this device: the phone app has not been signed in.
    case notSignedIn
    /// The stored token was refused (401/403).
    case notPermitted
    /// The host answered with something that is not a supervisor reply.
    case badReply(Int)
    /// The host is unreachable.
    case unreachable
}

/// Host and bearer token the phone app handed to the car surface.
struct CarPlayPanelCredentials: Codable, Equatable {
    let baseURL: URL
    let token: String
}

/// Credentials live in the app's own container: this target ships no extension, so an App Group
/// would cost a provisioning change for nothing.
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

/// The supervisor conversation, as the car sees it: one utterance in, one reply out.
///
/// The car never owns credentials; the phone app writes them, and a build without that bridge
/// reports `notSignedIn` instead of pretending to work.
protocol CarPlayPanelClient {
    /// Sends one owner utterance to the supervisor and returns what it said back.
    func converse(text: String) async throws -> String
}

/// One row of `POST /api/v1/supervisor/converse`, narrowed to what the car reads aloud.
private struct CarPlayConverseReply: Decodable {
    struct Message: Decodable {
        let text: String
    }

    let reply: Message
}

/// The real client.
struct HTTPCarPlayPanelClient: CarPlayPanelClient {
    let credentials: CarPlayPanelCredentials
    var session: URLSession = .shared

    private func request(_ path: String, method: String = "GET", body: Data? = nil) -> URLRequest {
        var request = URLRequest(url: credentials.baseURL.appendingPathComponent(path))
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
            default: throw CarPlayPanelError.badReply(http.statusCode)
            }
        } catch let error as CarPlayPanelError {
            throw error
        } catch {
            throw CarPlayPanelError.unreachable
        }
    }

    func converse(text: String) async throws -> String {
        let body: [String: Any] = [
            "text": text,
            "mentions": [String](),
            "requestId": UUID().uuidString,
        ]
        let data = try JSONSerialization.data(withJSONObject: body)
        let (status, payload) = try await send(request("api/v1/supervisor/converse", method: "POST", body: data))
        guard let decoded = try? JSONDecoder().decode(CarPlayConverseReply.self, from: payload) else {
            throw CarPlayPanelError.badReply(status)
        }
        return decoded.reply.text
    }
}
