import ExpoModulesCore
import WebKit

/// The page that prepares messages (packages/mail-html/src/offline.ts). It runs scripts, its own, so it
/// gets no network and no handler of the app: text goes in with a call and comes back as its result.
/// One piece of work at a time.
@MainActor
final class OfflinePage: NSObject, WKNavigationDelegate {
  private var web: WKWebView?
  private var opened: CheckedContinuation<Void, Error>?
  private var work: CheckedContinuation<String, Error>?
  /// The late end of work that was given up must not answer the work after it.
  private var round = 0

  func run(_ input: String, timeoutMs: Int) async throws -> String {
    guard work == nil else { throw PageFailed("the offline page is busy") }
    let timeout = Task { [weak self] in
      try await Task.sleep(nanoseconds: UInt64(timeoutMs) * 1_000_000)
      self?.close()
    }
    defer { timeout.cancel() }
    return try await withCheckedThrowingContinuation { continuation in
      work = continuation
      round += 1
      let mine = round
      Task {
        do {
          let web = try await self.ready(mine)
          let answer = try await web.callAsyncJavaScript("return ferryxMail.run(input)", arguments: ["input": input], contentWorld: .page)
          guard let text = answer as? String else { throw PageFailed("the message could not be prepared") }
          if mine == self.round { self.finish(.success(text)) }
        } catch {
          if mine == self.round { self.finish(.failure(error)) }
        }
      }
    }
  }

  /// Ends whatever runs, also a message that keeps the page busy: its process ends with the web view.
  func close() {
    let closed = PageFailed("the offline page was closed")
    web?.navigationDelegate = nil
    web?.stopLoading()
    web = nil
    opened?.resume(throwing: closed)
    opened = nil
    finish(.failure(closed))
  }

  private func finish(_ result: Result<String, Error>) {
    work?.resume(with: result)
    work = nil
  }

  private func ready(_ mine: Int) async throws -> WKWebView {
    if let web { return web }
    let rules = try await NetworkRules.load()
    // Given up meanwhile: the work after it opens a page of its own.
    guard mine == round, work != nil else { throw PageFailed("the offline page was closed") }
    guard
      let bundle = Bundle(for: OfflinePage.self).url(forResource: "FerryxMailWebview", withExtension: "bundle").flatMap(Bundle.init(url:)),
      let page = bundle.url(forResource: "offline", withExtension: "html")
    else { throw PageFailed("the app has no offline page") }
    let html = try String(contentsOf: page, encoding: .utf8)
    let configuration = WKWebViewConfiguration()
    configuration.websiteDataStore = .nonPersistent()
    configuration.userContentController.add(rules.none)
    let web = WKWebView(frame: .zero, configuration: configuration)
    web.navigationDelegate = self
    self.web = web
    try await withCheckedThrowingContinuation { continuation in
      opened = continuation
      web.loadHTMLString(html, baseURL: nil)
    }
    return web
  }

  func webView(_ webView: WKWebView, decidePolicyFor action: WKNavigationAction, decisionHandler: @escaping (WKNavigationActionPolicy) -> Void) {
    decisionHandler(opened != nil && action.request.url?.absoluteString == "about:blank" ? .allow : .cancel)
  }

  func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
    opened?.resume()
    opened = nil
  }

  func webViewWebContentProcessDidTerminate(_ webView: WKWebView) { close() }
}

final class PageFailed: GenericException<String> {
  override var code: String { "MAIL_PAGE_FAILED" }
  override var reason: String { param }
}
