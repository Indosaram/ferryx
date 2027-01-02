import PhotosUI
import UIKit
import UniformTypeIdentifiers

/// One of the system's pickers, and copies of what was chosen in the app's cache.
final class FilePicker: NSObject {
  typealias File = [String: Any]
  private let onDone: (Result<[File], Error>) -> Void
  private var isDone = false

  init(done: @escaping (Result<[File], Error>) -> Void) {
    onDone = done
  }

  /// A swipe down can be told twice: by the picker and by its presentation.
  private func done(_ result: Result<[File], Error>) {
    guard !isDone else { return }
    isDone = true
    onDone(result)
  }

  /// False where the device has no camera.
  func open(_ source: String, from presenter: UIViewController) -> Bool {
    let screen: UIViewController
    switch source {
    case "photos":
      var configuration = PHPickerConfiguration()
      configuration.filter = .images
      configuration.selectionLimit = 8
      // JPEG in place of HEIC: the computers read no HEIC.
      configuration.preferredAssetRepresentationMode = .compatible
      let picker = PHPickerViewController(configuration: configuration)
      picker.delegate = self
      screen = picker
    case "camera":
      guard UIImagePickerController.isSourceTypeAvailable(.camera) else { return false }
      let camera = UIImagePickerController()
      camera.sourceType = .camera
      camera.delegate = self
      screen = camera
    default:
      let picker = UIDocumentPickerViewController(forOpeningContentTypes: [.item], asCopy: true)
      picker.allowsMultipleSelection = true
      picker.delegate = self
      screen = picker
    }
    screen.presentationController?.delegate = self
    presenter.present(screen, animated: true)
    return true
  }

  private static func folder() throws -> URL {
    let folder = FileManager.default.temporaryDirectory.appendingPathComponent("composer/\(UUID().uuidString)", isDirectory: true)
    try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
    return folder
  }

  private static func describe(_ url: URL) throws -> File {
    let size = try url.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? 0
    return [
      "uri": url.absoluteString, "name": url.lastPathComponent, "size": size,
      "type": UTType(filenameExtension: url.pathExtension)?.preferredMIMEType ?? "application/octet-stream",
    ]
  }

  private static func jpeg(_ image: UIImage, name: String) throws -> File {
    let url = try folder().appendingPathComponent(name)
    guard let data = image.jpegData(compressionQuality: 0.85) else { throw CocoaError(.fileWriteUnknown) }
    try data.write(to: url)
    return try describe(url)
  }

  private static func copy(_ provider: NSItemProvider, done: @escaping (Result<File, Error>) -> Void) {
    provider.loadFileRepresentation(forTypeIdentifier: UTType.image.identifier) { source, error in
      done(Result {
        guard let source else { throw error ?? CocoaError(.fileReadUnknown) }
        let heic = UTType(filenameExtension: source.pathExtension).map { $0.conforms(to: .heic) || $0.conforms(to: .heif) } ?? false
        if heic, let image = UIImage(contentsOfFile: source.path) {
          return try jpeg(image, name: source.deletingPathExtension().lastPathComponent + ".jpg")
        }
        // The system removes its own copy when this returns.
        let target = try folder().appendingPathComponent(source.lastPathComponent)
        try FileManager.default.copyItem(at: source, to: target)
        return try describe(target)
      })
    }
  }
}

extension FilePicker: PHPickerViewControllerDelegate {
  func picker(_ picker: PHPickerViewController, didFinishPicking results: [PHPickerResult]) {
    picker.dismiss(animated: true)
    guard !results.isEmpty else { return done(.success([])) }
    var files = [File?](repeating: nil, count: results.count)
    var failure: Error?
    let group = DispatchGroup()
    for (index, result) in results.enumerated() {
      group.enter()
      Self.copy(result.itemProvider) { copied in
        DispatchQueue.main.async {
          switch copied {
          case .success(let file): files[index] = file
          case .failure(let error): failure = error
          }
          group.leave()
        }
      }
    }
    group.notify(queue: .main) {
      let copied = files.compactMap { $0 }
      if copied.isEmpty, let failure { self.done(.failure(failure)) } else { self.done(.success(copied)) }
    }
  }
}

extension FilePicker: UIDocumentPickerDelegate {
  func documentPicker(_ controller: UIDocumentPickerViewController, didPickDocumentsAt urls: [URL]) {
    done(Result { try urls.map(Self.describe) })
  }

  func documentPickerWasCancelled(_ controller: UIDocumentPickerViewController) {
    done(.success([]))
  }
}

extension FilePicker: UIImagePickerControllerDelegate, UINavigationControllerDelegate {
  func imagePickerController(_ picker: UIImagePickerController, didFinishPickingMediaWithInfo info: [UIImagePickerController.InfoKey: Any]) {
    picker.dismiss(animated: true)
    guard let image = info[.originalImage] as? UIImage else { return done(.success([])) }
    DispatchQueue.global(qos: .userInitiated).async {
      let file = Result { [try Self.jpeg(image, name: "photo.jpg")] }
      DispatchQueue.main.async { self.done(file) }
    }
  }

  func imagePickerControllerDidCancel(_ picker: UIImagePickerController) {
    picker.dismiss(animated: true)
    done(.success([]))
  }
}

extension FilePicker: UIAdaptivePresentationControllerDelegate {
  /// Swiped down: no delegate of a picker hears of that.
  func presentationControllerDidDismiss(_ presentationController: UIPresentationController) {
    done(.success([]))
  }
}
