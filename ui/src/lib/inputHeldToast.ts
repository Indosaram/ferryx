import { toast } from "../components/ui/sonner";
import { listenInputHeld, takeOverTerminalInput } from "./tauri";
import { plainError } from "./userFacingError";

/** Shows who holds a terminal's input when a desktop write is refused, and offers to take it. */
export function initInputHeldToasts(): () => void {
  const unlisten = listenInputHeld(({ sessionId, holder }) => {
    // One toast per terminal: every refused keystroke reports again.
    const id = `input-held:${sessionId}`;
    toast("Another device is typing in this terminal", {
      id,
      description: `In use by ${holder}. Your input was not sent.`,
      action: {
        label: "Take over",
        onClick: () => {
          takeOverTerminalInput(sessionId).catch((error: unknown) => {
            toast(plainError(error, "Couldn't take over this terminal.").text, { id });
          });
        },
      },
    });
  });
  return () => {
    void unlisten.then((stop) => stop());
  };
}
