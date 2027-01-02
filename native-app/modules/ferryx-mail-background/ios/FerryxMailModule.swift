import AudioToolbox
import ExpoModulesCore

/// The share sheet, which also saves to Files and opens in another app.
public class FerryxMailModule: Module {
  public func definition() -> ModuleDefinition {
    Name("FerryxMail")

    // The system's "new mail".
    Function("playNewMailSound") { AudioServicesPlaySystemSound(1000) }

    AsyncFunction("handOff") { (path: String, _: String, _: String, promise: Promise) in
      self.present(URL(fileURLWithPath: path), promise) {}
    }
    .runOnQueue(.main)

    AsyncFunction("handOffBytes") { (bytes: Data, name: String, _: String, promise: Promise) in
      let directory = FileManager.default.temporaryDirectory.appendingPathComponent("mail-\(UUID().uuidString)")
      do {
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        // Only the last component: the name comes from a mail.
        let last = (name as NSString).lastPathComponent
        let file = directory.appendingPathComponent(["", ".", "..", "/"].contains(last) ? "attachment" : last)
        try bytes.write(to: file, options: .completeFileProtection)
        DispatchQueue.main.async {
          self.present(file, promise) { try? FileManager.default.removeItem(at: directory) }
        }
      } catch {
        try? FileManager.default.removeItem(at: directory)
        promise.reject("ATTACHMENT_FAILED", error.localizedDescription)
      }
    }
  }

  private func present(_ file: URL, _ promise: Promise, done: @escaping () -> Void) {
    // UIKit drops a sheet that cannot be shown without telling anybody.
    guard let screen = appContext?.utilities?.currentViewController(), screen.presentedViewController == nil,
          !screen.isBeingDismissed, !(screen is UIActivityViewController)
    else {
      done()
      promise.reject("ATTACHMENT_FAILED", "no screen can show the share sheet")
      return
    }
    let sheet = UIActivityViewController(activityItems: [file], applicationActivities: nil)
    sheet.completionWithItemsHandler = { _, completed, _, error in
      done()
      if let error {
        promise.reject("ATTACHMENT_FAILED", error.localizedDescription)
      } else {
        promise.resolve(completed)
      }
    }
    // An iPad shows the sheet as a popover, which needs a place.
    if let popover = sheet.popoverPresentationController {
      popover.sourceView = screen.view
      popover.sourceRect = CGRect(x: screen.view.bounds.midX, y: screen.view.bounds.midY, width: 0, height: 0)
      popover.permittedArrowDirections = []
    }
    screen.present(sheet, animated: true)
  }
}
