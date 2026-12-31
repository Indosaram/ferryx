// Stands in for the parts of ExpoModulesCore the view uses, so that `Package.swift` can test the view
// itself without an app. The app builds against the real module; the podspec leaves this out.
import UIKit

public final class AppContext {}

open class ExpoView: UIView {
  public required init(appContext: AppContext? = nil) { super.init(frame: .zero) }
  @available(*, unavailable)
  public required init?(coder: NSCoder) { fatalError("not used") }
}

public final class EventDispatcher {
  public var handler: (([String: Any]) -> Void)?
  public init() {}
  public func callAsFunction(_ payload: [String: Any]) { handler?(payload) }
}

public struct Promise {
  private let resolved: (Any?) -> Void
  private let rejected: (String) -> Void

  public init(resolve: @escaping (Any?) -> Void, reject: @escaping (String) -> Void) {
    resolved = resolve
    rejected = reject
  }

  public func resolve(_ value: Any?) { resolved(value) }
  public func reject(_ code: String, _ message: String) { rejected(code) }
}
