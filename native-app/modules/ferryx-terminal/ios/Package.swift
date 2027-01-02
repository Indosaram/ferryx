// swift-tools-version:5.9
import PackageDescription

// Runs the module's tests on a simulator, against the stand-in for ExpoModulesCore in Stubs/:
//   xcodebuild test -scheme FerryxTerminal -destination 'platform=iOS Simulator,name=…'
// The app builds the podspec.
let package = Package(
  name: "FerryxTerminal",
  platforms: [.iOS("16.4")],
  // A product gives Xcode the scheme of the same name, which runs the tests.
  products: [.library(name: "FerryxTerminal", targets: ["FerryxTerminal"])],
  targets: [
    .target(name: "ExpoModulesCore", path: "Stubs"),
    .target(
      name: "FerryxTerminal",
      dependencies: ["ExpoModulesCore"],
      path: ".",
      exclude: ["Tests", "Stubs", "FerryxTerminal.podspec", "FerryxTerminalModule.swift"],
      sources: ["CellLayout.swift", "GridFrame.swift", "HangulComposer.swift", "InputSink.swift", "LineKeys.swift", "PastedImages.swift", "ScreenRenderer.swift", "ScreenText.swift", "TerminalView.swift", "TouchTracker.swift", "Viewport.swift"],
      resources: [.copy("Fonts")]
    ),
    .testTarget(name: "FerryxTerminalTests", dependencies: ["FerryxTerminal", "ExpoModulesCore"], path: "Tests")
  ]
)
