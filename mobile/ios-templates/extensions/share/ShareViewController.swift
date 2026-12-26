import Foundation
import UniformTypeIdentifiers
#if canImport(UIKit)
import UIKit

/// Share Extension (`FerryxShare.appex`).
///
/// Accepts shared text, URLs, images, PDFs and other files, transcodes HEIC images to JPEG, persists them into the
/// App Group inbox (`group.com.ferryx.mobile/share-inbox/<uuid>/`) with a sanitized filename and
/// `FileProtectionType.completeUntilFirstUserAuthentication`, and opens `ferryx://share?id=<uuid>`.
final class ShareViewController: UIViewController {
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
                } else if Self.isFile(provider) {
                    group.enter()
                    saveFile(provider: provider, into: inboxDir) { filename in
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
                            let filename = "shared-url.txt"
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
                        // A text file may arrive as its file URL; it is attached like any file.
                        if let url = obj as? URL, url.isFileURL {
                            if let filename = try? ShareFiles.copy(url, into: inboxDir) {
                                lock.lock()
                                savedFiles.append(filename)
                                lock.unlock()
                            }
                        } else if let text = obj as? String {
                            let filename = "shared-text.txt"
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
            let name = ShareFiles.sanitizeFilename(baseName, defaultExt: "jpg")

            if let jpegData = resolved.jpegData(compressionQuality: 0.85),
               let target = try? ShareFiles.claim(name, in: directory) {
                Self.writeProtected(jpegData, to: target)
                completion(target.lastPathComponent)
            } else {
                completion(nil)
            }
        }
    }

    /// A document or other file. A web address and shared text are data too, so those count
    /// only when they arrive as a file.
    private static func isFile(_ provider: NSItemProvider) -> Bool {
        if provider.hasItemConformingToTypeIdentifier(UTType.fileURL.identifier) { return true }
        return provider.hasItemConformingToTypeIdentifier(UTType.data.identifier)
            && !provider.hasItemConformingToTypeIdentifier(UTType.url.identifier)
            && !provider.hasItemConformingToTypeIdentifier(UTType.plainText.identifier)
    }

    private func saveFile(
        provider: NSItemProvider,
        into directory: URL,
        completion: @escaping (String?) -> Void
    ) {
        // The temporary file lives only until the handler returns, so it is copied inside it.
        let save = { (url: URL?) in
            completion(url.flatMap { try? ShareFiles.copy($0, into: directory) })
        }
        let contentType = provider.registeredTypeIdentifiers.first { identifier in
            guard let type = UTType(identifier) else { return false }
            return type.conforms(to: .data) && !type.conforms(to: .url)
        }
        if let contentType {
            _ = provider.loadFileRepresentation(forTypeIdentifier: contentType) { url, _ in save(url) }
        } else {
            provider.loadItem(forTypeIdentifier: UTType.fileURL.identifier, options: nil) { obj, _ in
                save(obj as? URL)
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
