import Foundation

/// Larger pictures are not kept whole: who uploads them refuses them anyway.
private let mostBytes = 30 * 1024 * 1024 + 1

/// Pictures the person pasted, kept in files until they are uploaded.
enum PastedImages {
  struct Kept {
    let token: String
    let mimeType: String
    let size: Int
  }

  private static let directory = FileManager.default.temporaryDirectory.appendingPathComponent("terminal-pastes", isDirectory: true)

  /// Removes what an app that was stopped in the middle left behind.
  static func clear() {
    try? FileManager.default.removeItem(at: directory)
  }

  static func keep(_ data: Data, mimeType: String) throws -> Kept {
    try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    let token = UUID().uuidString
    let part = data.prefix(mostBytes)
    try part.write(to: directory.appendingPathComponent(token))
    return Kept(token: token, mimeType: mimeType, size: part.count)
  }

  static func read(_ token: String, offset: Int, length: Int) throws -> String {
    guard offset >= 0, length >= 0 else { throw CocoaError(.fileReadUnknown) }
    let file = try FileHandle(forReadingFrom: url(token))
    defer { try? file.close() }
    try file.seek(toOffset: UInt64(offset))
    return (try file.read(upToCount: length) ?? Data()).base64EncodedString()
  }

  static func discard(_ token: String) {
    guard let url = try? url(token) else { return }
    try? FileManager.default.removeItem(at: url)
  }

  /// A token is a name this type gave, never a path.
  private static func url(_ token: String) throws -> URL {
    guard let name = UUID(uuidString: token) else { throw CocoaError(.fileNoSuchFile) }
    return directory.appendingPathComponent(name.uuidString)
  }
}
