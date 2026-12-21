import Foundation
import UniformTypeIdentifiers
#if canImport(UIKit)
import UIKit

/// Share Extension (`FerryxShare.appex`).
///
/// Accepts shared text, URLs, and images, transcodes HEIC images to JPEG, persists them into the
/// App Group inbox (`group.com.ferryx.mobile/share-inbox/<uuid>/`) with a sanitized filename and
/// `FileProtectionType.completeUntilFirstUserAuthentication`, and opens `ferryx://share?id=<uuid>`.
final class ShareViewController: UIViewController {
    private static let maxFilenameLength = 128

    override func viewDidAppear(_ animated: Bool) {
        super.viewDidAppear(animated)
        handleIncomingItems()
    }

    private func handleIncomingItems() {
        guard
            let items = extensionContext?.inputItems as? [NSExtensionItem],
            !items.isEmpty
        else {
            completeRequest()
            return
        }

        let shareId = UUID().uuidString.lowercased()
        guard let inboxDir = createShareDirectory(for: shareId) else {
            completeRequest()
            return
        }

        let group = DispatchGroup()
        var savedFiles: [String] = []
        let lock = NSLock()

        for item in items {
            for provider in item.attachments ?? [] {
                if provider.hasItemConformingToTypeIdentifier(UTType.image.identifier) {
                    group.enter()
                    loadImageAndSave(provider: provider, into: inboxDir) { filename in
                        if let filename {
                            lock.lock()
                            savedFiles.append(filename)
                            lock.unlock()
                        }
                        group.leave()
                    }
                } else if provider.hasItemConformingToTypeIdentifier(UTType.url.identifier) {
                    group.enter()
                    provider.loadItem(forTypeIdentifier: UTType.url.identifier, options: nil) { obj, _ in
                        if let url = obj as? URL {
                            let filename = Self.sanitizeFilename("shared-url.txt")
                            Self.writeProtected(Data(url.absoluteString.utf8), to: inboxDir.appendingPathComponent(filename))
                            lock.lock()
                            savedFiles.append(filename)
                            lock.unlock()
                        }
                        group.leave()
                    }
                } else if provider.hasItemConformingToTypeIdentifier(UTType.plainText.identifier) {
                    group.enter()
                    provider.loadItem(forTypeIdentifier: UTType.plainText.identifier, options: nil) { obj, _ in
                        if let text = obj as? String {
                            let filename = Self.sanitizeFilename("shared-text.txt")
                            Self.writeProtected(Data(text.utf8), to: inboxDir.appendingPathComponent(filename))
                            lock.lock()
                            savedFiles.append(filename)
                            lock.unlock()
                        }
                        group.leave()
                    }
                }
            }
        }

        group.notify(queue: .main) { [weak self] in
            if !savedFiles.isEmpty {
                let manifest: [String: Any] = [
                    "id": shareId,
                    "files": savedFiles,
                    "createdAt": ISO8601DateFormatter().string(from: Date()),
                ]
                if let manifestData = try? JSONSerialization.data(withJSONObject: manifest) {
                    Self.writeProtected(manifestData, to: inboxDir.appendingPathComponent("manifest.json"))
                }
                self?.openHostApp(shareId: shareId)
            }
            self?.completeRequest()
        }
    }

    private func loadImageAndSave(
        provider: NSItemProvider,
        into directory: URL,
        completion: @escaping (String?) -> Void
    ) {
        let isHEIC = provider.hasItemConformingToTypeIdentifier(UTType.heic.identifier)
            || provider.hasItemConformingToTypeIdentifier(UTType.heif.identifier)

        provider.loadItem(forTypeIdentifier: UTType.image.identifier, options: nil) { obj, _ in
            let image: UIImage?
            if let img = obj as? UIImage {
                image = img
            } else if let url = obj as? URL, let data = try? Data(contentsOf: url) {
                image = UIImage(data: data)
            } else if let data = obj as? Data {
                image = UIImage(data: data)
            } else {
                image = nil
            }

            guard let resolved = image else {
                completion(nil)
                return
            }

            let rawName = (obj as? URL)?.lastPathComponent ?? "shared-image.jpg"
            let baseName = isHEIC
                ? ((rawName as NSString).deletingPathExtension + ".jpg")
                : rawName
            let filename = Self.sanitizeFilename(baseName, defaultExt: "jpg")

            if let jpegData = resolved.jpegData(compressionQuality: 0.85) {
                Self.writeProtected(jpegData, to: directory.appendingPathComponent(filename))
                completion(filename)
            } else {
                completion(nil)
            }
        }
    }

    private func createShareDirectory(for shareId: String) -> URL? {
        guard let root = FileManager.default
            .containerURL(forSecurityApplicationGroupIdentifier: FerryxSharedConstants.appGroupIdentifier)
        else {
            return nil
        }
        let dir = root
            .appendingPathComponent(FerryxSharedConstants.shareInboxRelativePath, isDirectory: true)
            .appendingPathComponent(shareId, isDirectory: true)
        do {
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            try FileManager.default.setAttributes(
                [.protectionKey: FileProtectionType.completeUntilFirstUserAuthentication],
                ofItemAtPath: dir.path
            )
            return dir
        } catch {
            return nil
        }
    }

    private static func writeProtected(_ data: Data, to url: URL) {
        try? data.write(to: url, options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
    }

    static func sanitizeFilename(_ raw: String, defaultExt: String = "bin") -> String {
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

    private func openHostApp(shareId: String) {
        var components = URLComponents()
        components.scheme = FerryxSharedConstants.urlScheme
        components.host = "share"
        components.queryItems = [URLQueryItem(name: "id", value: shareId)]
        guard let url = components.url else { return }

        var responder: UIResponder? = self
        while let current = responder {
            if let application = current as? UIApplication {
                application.open(url, options: [:], completionHandler: nil)
                return
            }
            responder = current.next
        }
        extensionContext?.open(url, completionHandler: nil)
    }

    private func completeRequest() {
        extensionContext?.completeRequest(returningItems: nil, completionHandler: nil)
    }
}
#endif
