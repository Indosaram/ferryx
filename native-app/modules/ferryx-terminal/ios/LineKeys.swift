import ExpoModulesCore
import UIKit

/// Around a text field whose Enter sends: Shift+Enter on a hardware keyboard, which the field takes for Enter too, is a line break.
public final class LineKeys: ExpoView {
  let onLineBreak = EventDispatcher()

  public override var keyCommands: [UIKeyCommand]? {
    let command = UIKeyCommand(input: "\r", modifierFlags: .shift, action: #selector(lineBreak))
    command.wantsPriorityOverSystemBehavior = true
    return [command]
  }

  @objc private func lineBreak() { onLineBreak([:]) }
}
