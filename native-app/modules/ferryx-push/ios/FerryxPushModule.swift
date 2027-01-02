import ExpoModulesCore
import UserNotifications

/// What the alert settings and the tap need from the system (modules/ferryx-push/index.ts).
public class FerryxPushModule: Module {
  public func definition() -> ModuleDefinition {
    Name("FerryxPush")

    Events("token", "tap", "captured")

    Constant("provider") { "apns" }

    OnCreate {
      DispatchQueue.main.async { [weak self] in
        PushCenter.shared.listener = { event in
          switch event {
          case .token: self?.sendEvent("token")
          case .tap: self?.sendEvent("tap")
          case .captured: self?.sendEvent("captured", ["captured": PushCenter.shared.captured])
          }
        }
      }
    }

    AsyncFunction("permission") { (promise: Promise) in
      UNUserNotificationCenter.current().getNotificationSettings { promise.resolve(Self.name($0.authorizationStatus)) }
    }

    AsyncFunction("askPermission") { (promise: Promise) in
      let center = UNUserNotificationCenter.current()
      center.requestAuthorization(options: [.alert, .badge, .sound]) { _, error in
        if let error { return promise.reject("PUSH_PERMISSION_FAILED", error.localizedDescription) }
        center.getNotificationSettings { promise.resolve(Self.name($0.authorizationStatus)) }
      }
    }

    AsyncFunction("token") { (promise: Promise) in
      PushCenter.shared.currentToken { result in
        switch result {
        case let .success(token): promise.resolve(["token": token.value, "sandbox": token.sandbox])
        case let .failure(error): promise.reject("PUSH_TOKEN_FAILED", error.localizedDescription)
        }
      }
    }
    .runOnQueue(.main)

    AsyncFunction("ensureSealKey") { (grant: String) -> String in
      SealedPush.base64URLEncode(try PushStore.device(ownLedger: true).ensureKey(grant: grant))
    }

    AsyncFunction("resetLedger") { (grant: String) in
      try PushStore.device(ownLedger: true).resetLedger(grant: grant)
    }

    AsyncFunction("forgetSealKey") { (grant: String) in
      try PushStore.forgetKey(grant: grant)
    }

    AsyncFunction("takeTap") { PushCenter.shared.takeTap() }.runOnQueue(.main)

    AsyncFunction("captured") { PushCenter.shared.captured }.runOnQueue(.main)

    AsyncFunction("openSettings") {
      guard let url = URL(string: UIApplication.openNotificationSettingsURLString) else { return }
      UIApplication.shared.open(url)
    }
    .runOnQueue(.main)
  }

  private static func name(_ status: UNAuthorizationStatus) -> String {
    switch status {
    case .notDetermined: return "ask"
    case .denied: return "denied"
    default: return "granted"
    }
  }
}
