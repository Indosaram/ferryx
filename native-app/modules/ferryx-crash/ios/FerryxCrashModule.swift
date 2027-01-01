import ExpoModulesCore

public class FerryxCrashModule: Module {
  public func definition() -> ModuleDefinition {
    Name("FerryxCrash")
    Events("onQaCrash")

    Function("setEnabled") { (enabled: Bool) in CrashReporter.shared.setEnabled(enabled) }
    Function("isEnabled") { CrashReporter.shared.isEnabled }
    AsyncFunction("listReports") { CrashReporter.shared.reports() }
    Function("clearReports") { CrashReporter.shared.clear() }
  }
}
