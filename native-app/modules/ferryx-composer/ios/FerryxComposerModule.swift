import ExpoModulesCore
import GameController

public final class FerryxComposerModule: Module {
  private var picker: FilePicker?
  private var keyboardObserver: NSObjectProtocol?

  public func definition() -> ModuleDefinition {
    Name("FerryxComposer")
    Events("onKey")

    AsyncFunction("pick") { (source: String, promise: Promise) in
      guard self.picker == nil, let presenter = self.appContext?.utilities?.currentViewController() else {
        promise.reject("PICKER_BUSY", "another picker is open")
        return
      }
      let picker = FilePicker { result in
        self.picker = nil
        switch result {
        case .success(let files): promise.resolve(files)
        case .failure(let error): promise.reject("PICK_FAILED", error.localizedDescription)
        }
      }
      guard picker.open(source, from: presenter) else {
        promise.reject("CAMERA_UNAVAILABLE", "this device has no camera")
        return
      }
      self.picker = picker
    }.runOnQueue(.main)

    OnStartObserving("onKey") {
      DispatchQueue.main.async { self.listen() }
    }

    OnStopObserving("onKey") {
      DispatchQueue.main.async { self.stopListening() }
    }

    OnDestroy {
      DispatchQueue.main.async { self.stopListening() }
    }
  }

  private func listen() {
    guard keyboardObserver == nil else { return }
    attach()
    keyboardObserver = NotificationCenter.default.addObserver(forName: .GCKeyboardDidConnect, object: nil, queue: .main) { [weak self] _ in
      self?.attach()
    }
  }

  private func attach() {
    GCKeyboard.coalesced?.keyboardInput?.keyChangedHandler = { [weak self] keyboard, _, code, pressed in
      guard pressed, let key = Self.names[code] else { return }
      let held = { (codes: [GCKeyCode]) in codes.contains { keyboard.button(forKeyCode: $0)?.isPressed == true } }
      self?.sendEvent("onKey", [
        "key": key,
        "command": held([.leftGUI, .rightGUI, .leftControl, .rightControl]),
        "shift": held([.leftShift, .rightShift]),
        "alt": held([.leftAlt, .rightAlt]),
      ])
    }
  }

  private func stopListening() {
    if let keyboardObserver { NotificationCenter.default.removeObserver(keyboardObserver) }
    keyboardObserver = nil
    GCKeyboard.coalesced?.keyboardInput?.keyChangedHandler = nil
  }

  /// Only the keys the message box has a use for: nothing else a person types leaves this file.
  private static let names: [GCKeyCode: String] = [
    .returnOrEnter: "Enter", .keypadEnter: "Enter", .escape: "Escape", .upArrow: "ArrowUp", .downArrow: "ArrowDown",
    .leftArrow: "ArrowLeft", .rightArrow: "ArrowRight", .keyA: "a", .keyS: "s",
    .one: "1", .two: "2", .three: "3", .four: "4", .five: "5", .six: "6", .seven: "7", .eight: "8", .nine: "9",
  ]
}
