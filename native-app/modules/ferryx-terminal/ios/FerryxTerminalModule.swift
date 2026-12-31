import ExpoModulesCore
import UIKit

struct ThemeProp: Record {
  @Field var foreground: UIColor = .white
  @Field var background: UIColor = .black
  @Field var cursor: UIColor = .white
}

public class FerryxTerminalModule: Module {
  public func definition() -> ModuleDefinition {
    Name("FerryxTerminal")

    View(TerminalView.self) {
      Events("onInput", "onPaste", "onGeometryChange")

      Prop("fontSize") { (view: TerminalView, size: Double) in view.setFontSize(size) }
      Prop("optionAsMeta") { (view: TerminalView, meta: Bool?) in view.optionAsMeta = meta ?? false }
      Prop("theme") { (view: TerminalView, theme: ThemeProp) in
        view.setTheme(Theme(foreground: theme.foreground.cgColor, background: theme.background.cgColor, cursor: theme.cursor.cgColor))
      }

      AsyncFunction("applyFrame") { (view: TerminalView, frame: String, promise: Promise) in view.applyFrame(frame, promise) }
      AsyncFunction("reset") { (view: TerminalView) in view.reset() }
      AsyncFunction("send") { (view: TerminalView, text: String) in view.press(text) }
      AsyncFunction("focus") { (view: TerminalView) in _ = view.becomeFirstResponder() }
      AsyncFunction("blur") { (view: TerminalView) in _ = view.resignFirstResponder() }
    }
  }
}
