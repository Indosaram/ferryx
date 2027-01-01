import ExpoModulesCore
import WebKit

public class FerryxMigrationModule: Module {
  /// Used on the main queue. It answers a second stop with nothing.
  private weak var page: OldOriginPage?

  public func definition() -> ModuleDefinition {
    Name("FerryxMigration")

    AsyncFunction("runInOldOrigin") { (html: String, promise: Promise) in
      let page = OldOriginPage(html: html, promise: promise)
      self.page = page
      page.load()
    }
    .runOnQueue(.main)

    Function("stopOldOrigin") {
      self.stop()
    }

    OnDestroy {
      self.stop()
    }
  }

  private func stop() {
    DispatchQueue.main.async { self.page?.stop() }
  }
}

/// One hidden load of the previous app's origin, `tauri://localhost`. Its storage belongs to that
/// origin in the app's default web data store. The page comes from the app; nothing is fetched.
final class OldOriginPage: NSObject, WKURLSchemeHandler, WKScriptMessageHandler, WKNavigationDelegate {
  private static let scheme = "tauri"
  private static let address = URL(string: "tauri://localhost/")!

  private let html: Data
  private var promise: Promise?
  private var webView: WKWebView?

  init(html: String, promise: Promise) {
    self.html = Data(html.utf8)
    self.promise = promise
  }

  func load() {
    let configuration = WKWebViewConfiguration()
    configuration.websiteDataStore = .default()
    configuration.setURLSchemeHandler(self, forURLScheme: Self.scheme)
    // The content controller keeps this object until `finish`.
    configuration.userContentController.add(self, name: "ferryxMigration")
    let webView = WKWebView(frame: .zero, configuration: configuration)
    webView.navigationDelegate = self
    self.webView = webView
    webView.load(URLRequest(url: Self.address))
  }

  /// Gives up; the caller counts the time, because only time on screen counts.
  func stop() {
    finish(nil)
  }

  private func finish(_ answer: String?) {
    guard let promise else { return }
    self.promise = nil
    webView?.stopLoading()
    webView?.navigationDelegate = nil
    webView?.configuration.userContentController.removeScriptMessageHandler(forName: "ferryxMigration")
    webView = nil
    if let answer {
      promise.resolve(answer)
    } else {
      promise.reject("OLD_ORIGIN_UNREADABLE", "The previous app's storage could not be read")
    }
  }

  func userContentController(_ controller: WKUserContentController, didReceive message: WKScriptMessage) {
    finish(message.body as? String)
  }

  func webView(_ webView: WKWebView, start task: WKURLSchemeTask) {
    guard let url = task.request.url, url == Self.address else {
      task.didFailWithError(URLError(.fileDoesNotExist))
      return
    }
    task.didReceive(URLResponse(
      url: url, mimeType: "text/html", expectedContentLength: html.count, textEncodingName: "utf-8"))
    task.didReceive(html)
    task.didFinish()
  }

  func webView(_ webView: WKWebView, stop task: WKURLSchemeTask) {}

  func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
    finish(nil)
  }

  func webView(
    _ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error
  ) {
    finish(nil)
  }

  func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
    finish(nil)
  }
}
