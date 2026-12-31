import Foundation
import MetricKit
import UIKit

private var previousExceptionHandler: (@convention(c) (NSException) -> Void)?

/// Captures crashes and hangs into files that are not backed up, and only while the user has turned
/// it on. Uncaught exceptions, React Native's fatal JavaScript errors among them, are written as
/// they happen; signal crashes and system hang diagnostics come from MetricKit at a later start.
/// Only code locations are stored, never exception reasons. Nothing is sent anywhere.
final class CrashReporter: NSObject, MXMetricManagerSubscriber {
  static let shared = CrashReporter()

  private let enabledAtKey = "ferryx.crash.enabledAt"
  private let reportLimit = 20
  private let hangSeconds = 5.0
  private let lock = NSLock()
  private var watching = false
  private var active = false

  var isEnabled: Bool { UserDefaults.standard.double(forKey: enabledAtKey) > 0 }

  func start() {
    previousExceptionHandler = NSGetUncaughtExceptionHandler()
    NSSetUncaughtExceptionHandler { exception in
      CrashReporter.shared.record(exception)
      previousExceptionHandler?(exception)
    }
    let center = NotificationCenter.default
    center.addObserver(forName: UIApplication.didBecomeActiveNotification, object: nil, queue: .main) { _ in
      self.active = true
      self.watch()
    }
    center.addObserver(forName: UIApplication.willResignActiveNotification, object: nil, queue: .main) { _ in
      self.active = false
    }
    if isEnabled { MXMetricManager.shared.add(self) }
  }

  func setEnabled(_ enabled: Bool) {
    if enabled == isEnabled { return }
    if enabled {
      UserDefaults.standard.set(Date().timeIntervalSince1970, forKey: enabledAtKey)
      MXMetricManager.shared.add(self)
    } else {
      UserDefaults.standard.removeObject(forKey: enabledAtKey)
      MXMetricManager.shared.remove(self)
      clear()
    }
    DispatchQueue.main.async { self.watch() }
  }

  func reports() -> [String] {
    files().compactMap { try? String(contentsOf: $0, encoding: .utf8) }
  }

  func clear() {
    files().forEach { try? FileManager.default.removeItem(at: $0) }
  }

  private var directory: URL {
    var url = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
      .appendingPathComponent("ferryx-crash", isDirectory: true)
    try? FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
    var values = URLResourceValues()
    values.isExcludedFromBackup = true
    try? url.setResourceValues(values)
    return url
  }

  private func files() -> [URL] {
    let contents = try? FileManager.default.contentsOfDirectory(at: directory, includingPropertiesForKeys: nil)
    return (contents ?? []).sorted { $0.lastPathComponent < $1.lastPathComponent }
  }

  private func save(_ kind: String, _ fields: [String: Any]) {
    lock.lock()
    defer { lock.unlock() }
    let time = Int(Date().timeIntervalSince1970 * 1000)
    var report = fields
    report["kind"] = kind
    report["time"] = time
    report["appVersion"] = Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? ""
    report["build"] = Bundle.main.infoDictionary?["CFBundleVersion"] as? String ?? ""
    report["os"] = "ios " + ProcessInfo.processInfo.operatingSystemVersionString
    var system = utsname()
    uname(&system)
    report["device"] = withUnsafeBytes(of: &system.machine) { String(decoding: $0.prefix { $0 != 0 }, as: UTF8.self) }
    guard let data = try? JSONSerialization.data(withJSONObject: report) else { return }
    try? data.write(to: directory.appendingPathComponent("\(time)-\(kind).json"), options: .atomic)
    files().dropLast(reportLimit).forEach { try? FileManager.default.removeItem(at: $0) }
  }

  private func record(_ exception: NSException) {
    guard isEnabled else { return }
    // React Native puts the error message into the name of a fatal JavaScript exception, so only
    // the part before the first colon is a type.
    let type = String(exception.name.rawValue.prefix { $0 != ":" })
    var fields: [String: Any] = ["exceptions": [["type": type, "frames": Array(exception.callStackSymbols.prefix(60))]]]
    let isScript = type.hasPrefix("RCTFatalException")
    if isScript { fields["jsFrames"] = Self.jsFrames(exception.reason ?? "") }
    save(isScript ? "js" : "exception", fields)
  }

  /// "name@line:column" lines after the last ", stack:" marker, and nothing else.
  static func jsFrames(_ reason: String) -> [String] {
    guard let marker = reason.range(of: ", stack:", options: .backwards) else { return [] }
    let shape = "^[A-Za-z_$<>?][A-Za-z0-9_$<>?.]{0,79}@[0-9]{1,9}:[0-9]{1,9}$"
    return reason[marker.upperBound...].split(separator: "\n")
      .map { $0.trimmingCharacters(in: .whitespaces) }
      .filter { $0.range(of: shape, options: .regularExpression) != nil }
      .prefix(60).map { $0 }
  }

  /// One background thread that pings the main queue while the app is active. Main thread only.
  private func watch() {
    guard isEnabled, active, !watching else { return }
    watching = true
    Thread.detachNewThread {
      while DispatchQueue.main.sync(execute: { self.isEnabled && self.active || self.stopWatching() }) {
        let answered = DispatchSemaphore(value: 0)
        DispatchQueue.main.async { answered.signal() }
        if answered.wait(timeout: .now() + self.hangSeconds) == .timedOut {
          // The main thread's stack is not readable from here; MetricKit reports it later.
          self.save("hang", ["thread": "main"])
          answered.wait() // one report for one hang
        }
        Thread.sleep(forTimeInterval: 1)
      }
    }
  }

  private func stopWatching() -> Bool {
    watching = false
    return false
  }

  func didReceive(_ payloads: [MXDiagnosticPayload]) {
    let enabledAt = UserDefaults.standard.double(forKey: enabledAtKey)
    guard enabledAt > 0 else { return }
    for payload in payloads where payload.timeStampBegin.timeIntervalSince1970 >= enabledAt {
      // The call stack tree holds binary names, UUIDs and offsets only.
      for crash in payload.crashDiagnostics ?? [] {
        save("metric", ["signal": "signal \(crash.signal?.intValue ?? 0)", "callStackTree": Self.tree(crash.callStackTree)])
      }
      for hang in payload.hangDiagnostics ?? [] {
        save("hang", ["callStackTree": Self.tree(hang.callStackTree)])
      }
    }
  }

  private static func tree(_ tree: MXCallStackTree) -> Any {
    (try? JSONSerialization.jsonObject(with: tree.jsonRepresentation())) ?? [String: Any]()
  }
}
