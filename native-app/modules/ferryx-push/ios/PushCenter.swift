import UIKit
import UserNotifications

/// The push state of the running app, which starts before JavaScript does: the APNs token, the last
/// tap and whether the screen is recorded.
final class PushCenter: NSObject, UNUserNotificationCenterDelegate {
  static let shared = PushCenter()

  struct Token {
    let value: String
    let sandbox: Bool
  }

  enum Event {
    case token
    case tap
    case captured
  }

  private typealias Waiter = (Result<Token, Error>) -> Void

  /// Set while JavaScript runs. Main thread, like everything here.
  var listener: ((Event) -> Void)?
  private var token: Token?
  private var waiters: [Waiter] = []
  private var timeout: DispatchWorkItem?
  private var tap: [String: String]?

  func start() {
    UNUserNotificationCenter.current().delegate = self
    NotificationCenter.default.addObserver(forName: UIScreen.capturedDidChangeNotification, object: nil, queue: .main) { [weak self] _ in
      self?.listener?(.captured)
    }
    // Asks the person nothing. A changed token has to reach the computers even if the settings are never opened.
    UIApplication.shared.registerForRemoteNotifications()
  }

  var captured: Bool { UIScreen.main.isCaptured }

  /// Registers again when there is no token yet, so that an earlier failure is not final.
  func currentToken(_ answer: @escaping (Result<Token, Error>) -> Void) {
    if let token { return answer(.success(token)) }
    waiters.append(answer)
    UIApplication.shared.registerForRemoteNotifications()
    guard waiters.count == 1 else { return }
    // iOS says nothing while it cannot reach Apple.
    let timeout = DispatchWorkItem { [weak self] in self?.settle(.failure(NoAnswer())) }
    self.timeout = timeout
    DispatchQueue.main.asyncAfter(deadline: .now() + 30, execute: timeout)
  }

  private struct NoAnswer: LocalizedError {
    var errorDescription: String? { "Apple's push service did not answer. Check the connection of this phone." }
  }

  func registered(_ data: Data) {
    let value = data.map { String(format: "%02x", $0) }.joined()
    let changed = value != token?.value
    let token = Token(value: value, sandbox: Self.sandbox)
    self.token = token
    ferryx_push_store_token(value, token.sandbox)
    settle(.success(token))
    if changed { listener?(.token) }
  }

  func failed(_ error: Error) {
    NSLog("ferryx-push APNs registration failed: %@", error.localizedDescription)
    settle(.failure(error))
  }

  private func settle(_ result: Result<Token, Error>) {
    let waiting = waiters
    waiters = []
    timeout?.cancel()
    waiting.forEach { $0(result) }
  }

  /// A token works only at the APNs its signing profile names. The App Store removes the profile.
  private static let sandbox: Bool = {
    if let chosen = ProcessInfo.processInfo.environment["FERRYX_APNS_SANDBOX"] { return chosen == "1" || chosen == "true" }
    guard let url = Bundle.main.url(forResource: "embedded", withExtension: "mobileprovision"), let data = try? Data(contentsOf: url) else { return false }
    return apnsSandbox(profile: data)
  }()

  /// The profile is a property list inside a signature.
  static func apnsSandbox(profile: Data) -> Bool {
    guard
      let start = profile.range(of: Data("<?xml".utf8)),
      let end = profile.range(of: Data("</plist>".utf8), in: start.lowerBound..<profile.endIndex),
      let plist = try? PropertyListSerialization.propertyList(from: profile[start.lowerBound..<end.upperBound], format: nil) as? [String: Any],
      let entitlements = plist["Entitlements"] as? [String: Any]
    else { return false }
    return entitlements["aps-environment"] as? String == "development"
  }

  /// The silent push that takes an alert back, or a signal of the mail relay.
  func received(_ userInfo: [AnyHashable: Any], done: @escaping (UIBackgroundFetchResult) -> Void) {
    if let envelope = PushStore.envelope(in: userInfo), envelope.kind == "clear" {
      DispatchQueue.global(qos: .utility).async {
        guard (try? PushStore.device(ownLedger: true).open(envelope)) != nil else { return done(.noData) }
        PushStore.withdraw(envelope.structural_key) { done(.newData) }
      }
      return
    }
    let json = (try? JSONSerialization.data(withJSONObject: userInfo)).flatMap { String(data: $0, encoding: .utf8) }
    let taken = ferryx_push_handle_signal(json) { done(UIBackgroundFetchResult(rawValue: $0) ?? .noData) }
    if !taken { done(.noData) }
  }

  func takeTap() -> [String: String]? {
    defer { tap = nil }
    return tap
  }

  func userNotificationCenter(_ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse, withCompletionHandler done: @escaping () -> Void) {
    defer { done() }
    guard response.actionIdentifier == UNNotificationDefaultActionIdentifier else { return }
    let info = response.notification.request.content.userInfo
    let attention = (info["ferryx"] as? [String: Any])?["kind"] as? String == "attention-notice"
    // Without a link, the tap only opens the app.
    guard let url = attention ? "ferryx-mail-attention" : info["url"] as? String else { return }
    tap = ["url": url, "grant": info["ferryx_grant"] as? String ?? ""]
    listener?(.tap)
  }

  /// With the app in front. Nothing may end up in a recording.
  func userNotificationCenter(_ center: UNUserNotificationCenter, willPresent notification: UNNotification, withCompletionHandler show: @escaping (UNNotificationPresentationOptions) -> Void) {
    show(Self.presentation(captured: captured, level: notification.request.content.interruptionLevel))
  }

  static func presentation(captured: Bool, level: UNNotificationInterruptionLevel) -> UNNotificationPresentationOptions {
    captured ? [] : level == .passive ? [.list] : [.banner, .list, .sound]
  }
}
