// swift-tools-version:5.9
import PackageDescription

// Runs the tests of the code that needs no iOS: `swift test` on any Mac. The app builds the podspec.
let package = Package(
  name: "FerryxTerminal",
  platforms: [.macOS(.v13)],
  targets: [
    .target(
      name: "FerryxTerminal",
      path: ".",
      exclude: ["Tests", "FerryxTerminal.podspec"],
      sources: ["CellLayout.swift", "GridFrame.swift", "HangulComposer.swift", "InputSink.swift"]
    ),
    .testTarget(name: "FerryxTerminalTests", dependencies: ["FerryxTerminal"], path: "Tests")
  ]
)
