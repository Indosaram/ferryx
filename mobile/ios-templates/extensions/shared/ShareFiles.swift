import Foundation

/// Naming and copying rules of the share extension's inbox entry, the same as Android's
/// `ReceivedShareStore`; `src-tauri/src/mail/inbound.rs` reads the entry and applies the limits.
public enum ShareFiles {
    public static let maxFilenameLength = 128
    /// Kept in step with `MAX_TOTAL_BYTES` in `src-tauri/src/mail/inbound.rs`.
    public static let maxFileBytes = 25 * 1024 * 1024
    /// The reader's own file, which no shared file may replace.
    static let manifestName = "manifest.json"

    public static func sanitizeFilename(_ raw: String, defaultExt: String = "bin") -> String {
        let leaf = (raw.replacingOccurrences(of: "\\", with: "/") as NSString).lastPathComponent
        let cleaned = leaf.unicodeScalars.map { scalar -> String in
            let v = scalar.value
            let isSafe = (v >= 48 && v <= 57) || (v >= 65 && v <= 90) || (v >= 97 && v <= 122)
                || scalar == "-" || scalar == "_" || scalar == "."
            return isSafe ? String(scalar) : "_"
        }.joined()
        var trimmed = cleaned.trimmingCharacters(in: CharacterSet(charactersIn: "."))
        if trimmed.isEmpty {
            trimmed = "shared.\(defaultExt)"
        }
        if trimmed.count > maxFilenameLength {
            let ext = (trimmed as NSString).pathExtension
            if !ext.isEmpty && ext.count < 12 {
                let stemLimit = max(1, maxFilenameLength - ext.count - 1)
                let stem = String((trimmed as NSString).deletingPathExtension.prefix(stemLimit))
                trimmed = "\(stem).\(ext)"
            } else {
                trimmed = String(trimmed.prefix(maxFilenameLength))
            }
        }
        return trimmed
    }

    private static let naming = NSLock()

    /// An empty file at a free path. Items finish on different threads and may carry one name, so
    /// finding the name and taking it are one step.
    public static func claim(_ name: String, in directory: URL) throws -> URL {
        naming.lock()
        defer { naming.unlock() }
        let target = freeURL(name, in: directory)
        var attributes: [FileAttributeKey: Any] = [:]
        #if os(iOS)
        attributes[.protectionKey] = FileProtectionType.completeUntilFirstUserAuthentication
        #endif
        guard FileManager.default.createFile(atPath: target.path, contents: nil, attributes: attributes) else {
            throw CocoaError(.fileWriteUnknown)
        }
        return target
    }

    /// A path in `directory` for `name` that replaces nothing: two shared files may carry one name.
    public static func freeURL(_ name: String, in directory: URL) -> URL {
        var target = directory.appendingPathComponent(name)
        var copy = 1
        while target.lastPathComponent == manifestName || FileManager.default.fileExists(atPath: target.path) {
            copy += 1
            target = directory.appendingPathComponent("\(copy)-\(name)")
        }
        return target
    }

    /// Copies `source` in pieces, at most one byte past `limit`: enough for the reader to refuse
    /// it by name, without loading a large file into the extension's memory.
    public static func copy(_ source: URL, into directory: URL, limit: Int = maxFileBytes) throws -> String {
        let input = try FileHandle(forReadingFrom: source)
        defer { try? input.close() }
        let target = try claim(sanitizeFilename(source.lastPathComponent), in: directory)
        do {
            let output = try FileHandle(forWritingTo: target)
            defer { try? output.close() }
            var left = limit + 1
            while left > 0, let chunk = try input.read(upToCount: min(left, 64 * 1024)), !chunk.isEmpty {
                try output.write(contentsOf: chunk)
                left -= chunk.count
            }
        } catch {
            try? FileManager.default.removeItem(at: target)
            throw error
        }
        return target.lastPathComponent
    }
}
