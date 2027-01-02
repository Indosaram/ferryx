import ExpoModulesCore
import UIKit
import WebKit

/// Opens the system's print sheet for one page.
@MainActor
enum PrintedPage {
  static func print(_ html: String, title: String, over view: UIView?) async throws {
    let page = LockedPage(frame: CGRect(x: 0, y: 0, width: 612, height: 792))
    try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
      var waiting: CheckedContinuation<Void, Error>? = continuation
      page.onShown = {
        waiting?.resume()
        waiting = nil
      }
      page.onGone = {
        waiting?.resume(throwing: PrintFailed())
        waiting = nil
      }
      page.show(html, pictures: false)
    }
    let printer = UIPrintInteractionController.shared
    let info = UIPrintInfo.printInfo()
    info.jobName = title
    info.outputType = .general
    printer.printInfo = info
    printer.printFormatter = page.web.viewPrintFormatter()
    // The page has to live as long as the sheet.
    let done: UIPrintInteractionController.CompletionHandler = { _, _, _ in withExtendedLifetime(page) {} }
    let opened: Bool
    if UIDevice.current.userInterfaceIdiom == .pad, let view {
      opened = printer.present(from: CGRect(x: view.bounds.maxX - 44, y: view.safeAreaInsets.top, width: 1, height: 1), in: view, animated: true, completionHandler: done)
    } else {
      opened = printer.present(animated: true, completionHandler: done)
    }
    if !opened { throw PrintFailed() }
  }
}

final class PrintFailed: Exception {
  override var code: String { "PRINT_FAILED" }
  override var reason: String { "the print sheet did not open" }
}
