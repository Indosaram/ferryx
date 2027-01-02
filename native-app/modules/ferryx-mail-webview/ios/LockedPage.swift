import WebKit

/// The second guard, behind the policy in the page: WebKit itself refuses every address that is not allowed.
@MainActor
struct NetworkRules {
  /// Nothing at all.
  let none: WKContentRuleList
  /// Pictures over https and nothing else.
  let pictures: WKContentRuleList

  private static var compiled: NetworkRules?

  /// Fails when WebKit does not take the rules. Then no message may be shown in a page.
  static func load() async throws -> NetworkRules {
    if let compiled { return compiled }
    let everything = #"{"trigger":{"url-filter":"^[a-z][a-z0-9+.-]*://"},"action":{"type":"block"}}"#
    let secure = #"{"trigger":{"url-filter":"^https://","resource-type":["image"]},"action":{"type":"ignore-previous-rules"}}"#
    let rules = NetworkRules(
      none: try await compile("ferryx-mail-none", "[\(everything)]"),
      pictures: try await compile("ferryx-mail-pictures", "[\(everything),\(secure)]")
    )
    compiled = rules
    return rules
  }

  private static func compile(_ name: String, _ source: String) async throws -> WKContentRuleList {
    guard let list = try await WKContentRuleListStore.default().compileContentRuleList(forIdentifier: name, encodedContentRuleList: source) else {
      throw CocoaError(.featureUnsupported)
    }
    return list
  }
}

/// A web view with everything taken away that a message could use: scripts, storage, previews of links
/// and, until `show(pictures: true)`, the network.
@MainActor
final class LockedPage: NSObject, WKNavigationDelegate {
  let web: WKWebView
  var onLink: (URL) -> Void = { _ in }
  var onShown: () -> Void = {}
  /// The process of the page ended, or the page cannot be made safe.
  var onGone: () -> Void = {}
  private var loading: Task<Void, Never>?

  init(frame: CGRect) {
    let configuration = WKWebViewConfiguration()
    configuration.websiteDataStore = .nonPersistent()
    configuration.defaultWebpagePreferences.allowsContentJavaScript = false
    configuration.preferences.javaScriptCanOpenWindowsAutomatically = false
    // Would send parts of the addresses in a message away to look them up.
    configuration.preferences.isFraudulentWebsiteWarningEnabled = false
    configuration.dataDetectorTypes = []
    configuration.mediaTypesRequiringUserActionForPlayback = .all
    configuration.allowsAirPlayForMediaPlayback = false
    web = WKWebView(frame: frame, configuration: configuration)
    super.init()
    web.navigationDelegate = self
    // The preview of a long press would load the address.
    web.allowsLinkPreview = false
    web.allowsBackForwardNavigationGestures = false
    web.scrollView.contentInsetAdjustmentBehavior = .never
    web.scrollView.bounces = false
  }

  func show(_ html: String, pictures: Bool) {
    web.stopLoading()
    loading?.cancel()
    loading = Task { [weak self] in
      do {
        let rules = try await NetworkRules.load()
        guard let self, !Task.isCancelled else { return }
        let controller = self.web.configuration.userContentController
        controller.removeAllContentRuleLists()
        controller.add(pictures ? rules.pictures : rules.none)
        self.web.loadHTMLString(html, baseURL: nil)
      } catch {
        if !Task.isCancelled { self?.onGone() }
      }
    }
  }

  func webView(_ webView: WKWebView, decidePolicyFor action: WKNavigationAction, decisionHandler: @escaping (WKNavigationActionPolicy) -> Void) {
    if action.navigationType == .linkActivated, let url = action.request.url { onLink(url) }
    let isPage = action.navigationType == .other && action.targetFrame?.isMainFrame == true && action.request.url?.absoluteString == "about:blank"
    decisionHandler(isPage ? .allow : .cancel)
  }

  func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) { onShown() }

  func webViewWebContentProcessDidTerminate(_ webView: WKWebView) { onGone() }
}
