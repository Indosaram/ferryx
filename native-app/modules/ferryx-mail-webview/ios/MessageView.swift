import ExpoModulesCore
import WebKit

/// One field for everything, so that a page is never shown with the permission of another.
struct MessagePage: Record {
  @Field var id = ""
  @Field var html = ""
  @Field var pictures = false
}

/// Shows a prepared message in full height; the list around it scrolls.
final class MessageView: ExpoView {
  let onHeight = EventDispatcher()
  let onLink = EventDispatcher()
  let onFailed = EventDispatcher()

  private let locked = LockedPage(frame: CGRect(x: 0, y: 0, width: 320, height: 1))
  private var size: NSKeyValueObservation?
  private var page: MessagePage?
  private var revived = false
  /// False until the page of `page` replaced the one before it, whose height is not its own.
  private var shown = false
  private var reported: CGFloat = 0
  /// As the old app had it: a longer message scrolls inside.
  private static let maxHeight: CGFloat = 50_000

  required init(appContext: AppContext? = nil) {
    super.init(appContext: appContext)
    clipsToBounds = true
    backgroundColor = .clear
    locked.web.isOpaque = false
    locked.web.backgroundColor = .clear
    locked.web.scrollView.backgroundColor = .clear
    addSubview(locked.web)
    locked.onLink = { [weak self] url in
      guard let self, let page = self.page else { return }
      self.onLink(["id": page.id, "url": url.absoluteString])
    }
    locked.onShown = { [weak self] in
      self?.shown = true
      self?.fitToContent()
    }
    locked.onGone = { [weak self] in self?.revive() }
    size = locked.web.scrollView.observe(\.contentSize) { [weak self] _, _ in
      MainActor.assumeIsolated { self?.fitToContent() }
    }
  }

  func show(_ next: MessagePage) {
    // React may give the same page again, and loading it again would ask for its pictures again.
    if let page, page.id == next.id, page.html == next.html, page.pictures == next.pictures { return }
    page = next
    revived = false
    load()
  }

  private func load() {
    guard let page else { return }
    shown = false
    reported = 0
    startLow()
    locked.show(page.html, pictures: page.pictures)
  }

  private func revive() {
    guard let page else { return }
    if revived {
      onFailed(["id": page.id])
    } else {
      revived = true
      load()
    }
  }

  override func layoutSubviews() {
    super.layoutSubviews()
    guard bounds.width > 0, locked.web.frame.width != bounds.width else { return }
    startLow()
    // A page that is as tall at this width as before changes nothing that would be observed.
    let laidOut = WKSnapshotConfiguration()
    laidOut.rect = CGRect(x: 0, y: 0, width: 1, height: 1)
    laidOut.afterScreenUpdates = true
    locked.web.takeSnapshot(with: laidOut) { [weak self] _, _ in self?.fitToContent() }
  }

  /// A page is never measured lower than its web view, so each measuring starts from the bottom.
  private func startLow() {
    locked.web.frame = CGRect(x: 0, y: 0, width: bounds.width > 0 ? bounds.width : 320, height: 1)
  }

  private func fitToContent() {
    guard shown, bounds.width > 0, let page else { return }
    let scroll = locked.web.scrollView
    let height = min(scroll.contentSize.height.rounded(.up), Self.maxHeight)
    guard height > 1 else { return }
    scroll.isScrollEnabled = scroll.contentSize.width > bounds.width + 1 || scroll.contentSize.height > Self.maxHeight
    if locked.web.frame.height != height { locked.web.frame.size.height = height }
    if height != reported {
      reported = height
      onHeight(["id": page.id, "height": height])
    }
  }
}
