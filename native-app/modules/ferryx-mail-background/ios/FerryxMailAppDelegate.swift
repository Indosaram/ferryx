import ExpoModulesCore

/// In the Rust core, which the app links statically (`push/ios.rs`).
@_silgen_name("ferryx_push_register_refresh_task")
private func registerRefreshTask()

public class FerryxMailAppDelegate: ExpoAppDelegateSubscriber {
  public func application(
    _ application: UIApplication,
    didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]? = nil
  ) -> Bool {
    // iOS takes a task's handler only before the launch has ended, also when it launches the app for it.
    registerRefreshTask()
    return true
  }
}
